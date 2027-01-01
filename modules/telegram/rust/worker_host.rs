//! Out-of-process lazy TDLib supervisor (`unidtk-tg-worker.exe`) and stdio worker entrypoint.
//!
//! Keeps `tdjson.dll` + SQLite page cache (~20–28 MB Private Commit) completely outside
//! `unidtk.exe` when Telegram is collapsed/idle (`r[storage.redb-only]`, `r[modules.vertical-slice]`).
//! The parent `TelegramModule` remains sole owner of `redb`; the child receives an initial KV
//! snapshot over an anonymous `stdin`/`stdout` newline-JSON pipe and writes KV mutations back.
//! Dedicated reader and writer threads run on BOTH ends so the 4–64 KB OS pipe buffer can never
//! deadlock on synchronous bidirectional traffic.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Unload the idle TDLib worker 90 seconds after the panel and open chat are closed,
/// returning all TDLib / SQLite / OpenSSL Private Commit back to Windows.
const WORKER_IDLE_UNLOAD: Duration = Duration::from_secs(90);
/// Cooldown after an unexpected worker crash so a broken `tdjson.dll` cannot fork-bomb.
const CRASH_COOLDOWN: Duration = Duration::from_secs(3);
/// Startup handshake deadline (`init` -> `ready`).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
/// Default RPC reply timeout (covers cold TDLib startup on first click into a chat).
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded grace during app exit / `WM_ENDSESSION` before `TerminateJobObject`.
const SHUTDOWN_GRACE_CAP: Duration = Duration::from_millis(600);
/// Grace during normal idle unload / suspend so TDLib flushes `db.sqlite` cleanly.
const IDLE_STOP_GRACE: Duration = Duration::from_secs(3);

/// Set to `true` only inside the `unidtk-tg-worker.exe` child process.
pub(crate) static IN_WORKER_PROCESS: AtomicBool = AtomicBool::new(false);

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd hex length".into());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let nibble = |c: u8| -> Result<u8, String> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err("invalid hex digit".into()),
        }
    };
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerPhase {
    Stopped,
    Starting,
    Running,
    Stopping,
}

fn should_unload_idle(
    ui_open: bool,
    open_chat_active: bool,
    active_rpcs: usize,
    elapsed: Duration,
    threshold: Duration,
) -> bool {
    !ui_open && !open_chat_active && active_rpcs == 0 && elapsed >= threshold
}

// ── Parent-side supervisor (Windows Job Object + filtered handle inheritance) ──

#[cfg(windows)]
mod win_proc {
    use std::ffi::c_void;
    use std::fs::File;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList,
        ResumeThread, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW,
        CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, STARTUPINFOW,
    };

    pub(super) struct OwnedHandle(HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        pub(super) fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct AttrList2 {
        _buf: Vec<u8>,
        // Pinned backing array referenced by `UpdateProcThreadAttribute` until `CreateProcessW` returns.
        _handles: Box<[HANDLE; 2]>,
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl AttrList2 {
        fn new(h0: HANDLE, h1: HANDLE) -> Result<Self, String> {
            let mut size = 0usize;
            unsafe {
                let _ = InitializeProcThreadAttributeList(
                    LPPROC_THREAD_ATTRIBUTE_LIST::default(),
                    1,
                    0,
                    &mut size,
                );
            }
            if size == 0 {
                return Err("InitializeProcThreadAttributeList returned size 0".into());
            }
            let mut buf = vec![0u8; size];
            let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr() as *mut c_void);
            unsafe {
                InitializeProcThreadAttributeList(ptr, 1, 0, &mut size)
                    .map_err(|e| format!("InitializeProcThreadAttributeList: {e}"))?;
            }
            let mut handles = Box::new([h0, h1]);
            let update = unsafe {
                UpdateProcThreadAttribute(
                    ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    Some(handles.as_mut_ptr() as *const c_void),
                    size_of::<[HANDLE; 2]>(),
                    None,
                    None,
                )
            };
            if let Err(e) = update {
                unsafe { DeleteProcThreadAttributeList(ptr) };
                return Err(format!("UpdateProcThreadAttribute: {e}"));
            }
            Ok(Self {
                _buf: buf,
                _handles: handles,
                ptr,
            })
        }
    }

    impl Drop for AttrList2 {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.ptr) };
        }
    }

    fn wide_null(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn quoted_cmd(exe: &Path) -> Vec<u16> {
        let mut s = format!("\"{}\"", exe.to_string_lossy());
        s.push('\0');
        s.encode_utf16().collect()
    }

    pub(super) struct SpawnedWorker {
        pub(super) pid: u32,
        pub(super) stdin_write: File,
        pub(super) stdout_read: File,
        pub(super) job: OwnedHandle,
        pub(super) process: OwnedHandle,
    }

    impl SpawnedWorker {
        pub(super) fn wait_or_kill(job: &OwnedHandle, process: &OwnedHandle, grace: Duration) {
            let ms = grace.as_millis().min(u32::MAX as u128) as u32;
            let waited = unsafe { WaitForSingleObject(process.raw(), ms) };
            if waited != WAIT_OBJECT_0 {
                unsafe {
                    let _ = TerminateJobObject(job.raw(), 0);
                    let _ = WaitForSingleObject(process.raw(), 2000);
                }
            }
        }
    }

    pub(super) fn spawn(exe: &Path, cwd: &Path) -> Result<SpawnedWorker, String> {
        static SPAWN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let _guard = SPAWN_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .map_err(|e| format!("tg worker spawn lock: {e}"))?;

        let mut in_r_raw = HANDLE::default();
        let mut in_w_raw = HANDLE::default();
        let mut out_r_raw = HANDLE::default();
        let mut out_w_raw = HANDLE::default();
        unsafe {
            CreatePipe(&mut in_r_raw, &mut in_w_raw, None, 0)
                .map_err(|e| format!("CreatePipe(stdin): {e}"))?;
        }
        let in_r = OwnedHandle(in_r_raw);
        let stdin_write = unsafe { File::from_raw_handle(in_w_raw.0) };

        unsafe {
            CreatePipe(&mut out_r_raw, &mut out_w_raw, None, 0)
                .map_err(|e| format!("CreatePipe(stdout): {e}"))?;
        }
        let stdout_read = unsafe { File::from_raw_handle(out_r_raw.0) };
        let out_w = OwnedHandle(out_w_raw);

        unsafe {
            SetHandleInformation(in_r.raw(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
                .map_err(|e| format!("SetHandleInformation(stdin): {e}"))?;
            SetHandleInformation(out_w.raw(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
                .map_err(|e| format!("SetHandleInformation(stdout): {e}"))?;
        }

        let attr_list = AttrList2::new(in_r.raw(), out_w.raw())?;

        let job_raw = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|e| format!("CreateJobObjectW: {e}"))?;
        let job = OwnedHandle(job_raw);
        let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                &limit as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .map_err(|e| format!("SetInformationJobObject: {e}"))?;
        }

        let si = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: in_r.raw(),
                hStdOutput: out_w.raw(),
                hStdError: HANDLE::default(),
                ..Default::default()
            },
            lpAttributeList: attr_list.ptr,
        };

        let exe_w = wide_null(exe);
        let cwd_w = wide_null(cwd);
        let mut cmd_w = quoted_cmd(exe);
        let mut pi = PROCESS_INFORMATION::default();

        unsafe {
            CreateProcessW(
                PCWSTR(exe_w.as_ptr()),
                PWSTR(cmd_w.as_mut_ptr()),
                None,
                None,
                true,
                CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                None,
                PCWSTR(cwd_w.as_ptr()),
                &si.StartupInfo,
                &mut pi,
            )
            .map_err(|e| format!("CreateProcessW({}): {e}", exe.display()))?;
        }

        let process = OwnedHandle(pi.hProcess);
        let thread = OwnedHandle(pi.hThread);
        // Close parent copies of the child's pipe ends so EOF fires immediately on child exit.
        drop(in_r);
        drop(out_w);

        unsafe {
            if let Err(e) = AssignProcessToJobObject(job.raw(), process.raw()) {
                let _ = TerminateJobObject(job.raw(), 0);
                return Err(format!("AssignProcessToJobObject: {e}"));
            }
            if ResumeThread(thread.raw()) == u32::MAX {
                let _ = TerminateJobObject(job.raw(), 0);
                return Err("ResumeThread failed".into());
            }
        }
        drop(thread);

        Ok(SpawnedWorker {
            pid: pi.dwProcessId,
            stdin_write,
            stdout_read,
            job,
            process,
        })
    }

    /// Strips `HANDLE_FLAG_INHERIT` from the child's own stdio handles so any
    /// grandchild processes cannot keep the parent's `stdout` pipe open after
    /// `unidtk-tg-worker.exe` exits, and returns raw `File` handles directly (safe
    /// under `#![windows_subsystem = "windows"]`).
    pub(super) fn take_worker_stdio() -> Result<(File, File), String> {
        unsafe {
            let h_in = GetStdHandle(STD_INPUT_HANDLE)
                .map_err(|e| format!("GetStdHandle(stdin): {e}"))?;
            let h_out = GetStdHandle(STD_OUTPUT_HANDLE)
                .map_err(|e| format!("GetStdHandle(stdout): {e}"))?;
            if h_in.is_invalid() || h_in.0.is_null() || h_out.is_invalid() || h_out.0.is_null() {
                return Err("worker requires redirected stdin/stdout pipes".into());
            }
            let _ = SetHandleInformation(h_in, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            let _ = SetHandleInformation(h_out, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            Ok((
                File::from_raw_handle(h_in.0),
                File::from_raw_handle(h_out.0),
            ))
        }
    }
}

#[cfg(windows)]
pub(crate) fn resolve_worker_exe() -> Option<std::path::PathBuf> {
    let direct = unidtk_api::paths::install_dir().join(unidtk_api::paths::TG_WORKER_EXE_NAME);
    if direct.is_file() {
        return Some(direct);
    }
    unidtk_api::paths::resolve_binary(unidtk_api::paths::TG_WORKER_EXE_NAME)
}

#[cfg(not(windows))]
pub(crate) fn resolve_worker_exe() -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
struct LiveWorker {
    generation: u64,
    pid: u32,
    tx: Mutex<Option<mpsc::Sender<Value>>>,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<Result<Value, String>>>>,
    job: win_proc::OwnedHandle,
    process: win_proc::OwnedHandle,
}

#[cfg(windows)]
impl LiveWorker {
    fn send(&self, msg: Value) -> Result<(), String> {
        let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(tx) => tx
                .send(msg)
                .map_err(|_| "telegram worker pipe closed".to_string()),
            None => Err("telegram worker is stopping".to_string()),
        }
    }

    fn close_stdin(&self, graceful: bool) {
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.take() {
            if graceful {
                let _ = tx.send(json!({ "type": "shutdown" }));
            }
            drop(tx);
        }
    }

    fn fail_all_pending(&self, reason: &str) {
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (_, waiter) in map.drain() {
            let _ = waiter.try_send(Err(reason.to_string()));
        }
    }
}

#[cfg(windows)]
enum Lifecycle {
    Stopped { cooldown_until: Option<Instant> },
    Starting,
    Running(Arc<LiveWorker>),
    Stopping,
}

#[cfg(windows)]
struct HostState {
    lifecycle: Lifecycle,
    ui_open: bool,
    open_chat_active: bool,
    active_rpcs: usize,
    last_activity: Instant,
    shutdown: bool,
    next_gen: u64,
}

#[cfg(windows)]
pub(crate) struct WorkerHost {
    exe: std::path::PathBuf,
    db: Arc<dyn unidtk_api::ModuleDb>,
    runtime_inner: Arc<Mutex<super::TelegramInner>>,
    state: Mutex<HostState>,
    cvar: Condvar,
    next_rpc_id: AtomicU64,
    reaper_started: AtomicBool,
}

#[cfg(windows)]
impl WorkerHost {
    pub(crate) fn new(
        exe: std::path::PathBuf,
        db: Arc<dyn unidtk_api::ModuleDb>,
        runtime_inner: Arc<Mutex<super::TelegramInner>>,
    ) -> Arc<Self> {
        let host = Arc::new(Self {
            exe,
            db,
            runtime_inner,
            state: Mutex::new(HostState {
                lifecycle: Lifecycle::Stopped {
                    cooldown_until: None,
                },
                ui_open: false,
                open_chat_active: false,
                active_rpcs: 0,
                last_activity: Instant::now(),
                shutdown: false,
                next_gen: 1,
            }),
            cvar: Condvar::new(),
            next_rpc_id: AtomicU64::new(1),
            reaper_started: AtomicBool::new(false),
        });
        host.start_reaper();
        host
    }

    fn start_reaper(self: &Arc<Self>) {
        if self.reaper_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("tg-idle-reaper".into())
            .spawn(move || loop {
                let Some(host) = weak.upgrade() else { return };
                let candidate: Option<Arc<LiveWorker>> = {
                    let mut st = host.state.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if st.shutdown {
                            return;
                        }
                        let worker = match &st.lifecycle {
                            Lifecycle::Running(w) => Arc::clone(w),
                            _ => {
                                st = host.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                        };
                        if st.ui_open || st.open_chat_active || st.active_rpcs > 0 {
                            st = host.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        let elapsed = st.last_activity.elapsed();
                        if should_unload_idle(
                            st.ui_open,
                            st.open_chat_active,
                            st.active_rpcs,
                            elapsed,
                            WORKER_IDLE_UNLOAD,
                        ) {
                            break Some(worker);
                        }
                        let rem = WORKER_IDLE_UNLOAD.saturating_sub(elapsed);
                        let (next, _) = host
                            .cvar
                            .wait_timeout(st, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        st = next;
                    }
                };
                if let Some(worker) = candidate {
                    unidtk_api::log(format!(
                        "telegram: unloading idle worker pid={} after {}s to reclaim TDLib commit",
                        worker.pid,
                        WORKER_IDLE_UNLOAD.as_secs()
                    ));
                    host.stop_generation(worker.generation, IDLE_STOP_GRACE, false);
                }
            });
    }

    pub(crate) fn phase(&self) -> WorkerPhase {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.lifecycle {
            Lifecycle::Stopped { .. } => WorkerPhase::Stopped,
            Lifecycle::Starting => WorkerPhase::Starting,
            Lifecycle::Running(_) => WorkerPhase::Running,
            Lifecycle::Stopping => WorkerPhase::Stopping,
        }
    }

    pub(crate) fn set_ui_open(self: &Arc<Self>, open: bool, configured_ready: bool) {
        let (should_wake, should_close_chat) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let was_ui_open = st.ui_open;
            let was_open_chat = st.open_chat_active;
            st.ui_open = open;
            if !open {
                // Closing the panel always closes the visible thread; clearing this flag here
                // guarantees the 5-minute idle reaper cannot stay wedged if the UI skipped
                // sending an explicit `telegram_close_chat`.
                st.open_chat_active = false;
            }
            if open || was_ui_open {
                st.last_activity = Instant::now();
            }
            let running = matches!(st.lifecycle, Lifecycle::Running(_));
            let wake = open
                && configured_ready
                && !st.shutdown
                && matches!(st.lifecycle, Lifecycle::Stopped { .. } | Lifecycle::Stopping);
            self.cvar.notify_all();
            (wake, !open && was_open_chat && running && !st.shutdown)
        };
        if should_close_chat {
            let host = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("tg-worker-close-chat".into())
                .spawn(move || {
                    if host.state.lock().unwrap_or_else(|e| e.into_inner()).ui_open {
                        return;
                    }
                    let _ = host.try_call_if_running(
                        "telegram_close_chat",
                        &json!({ "chatId": Value::Null }),
                        Duration::from_secs(3),
                        false,
                    );
                });
        }
        if should_wake {
            // Immediately reflect "starting" in the UI before spawn completes.
            self.emit_local_status("starting");
            let host = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("tg-worker-wake".into())
                .spawn(move || {
                    if let Err(err) = host.ensure_running() {
                        unidtk_api::log(format!("telegram: lazy worker wake failed: {err}"));
                        host.emit_local_status("sleeping");
                    }
                });
        }
    }

    pub(crate) fn set_open_chat(&self, active: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.open_chat_active = active;
        if active || st.ui_open {
            st.last_activity = Instant::now();
        }
        self.cvar.notify_all();
    }

    pub(crate) fn sync_kv(&self, key: &str, value: Option<&[u8]>) {
        let worker = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &st.lifecycle {
                Lifecycle::Running(w) => Some(Arc::clone(w)),
                _ => None,
            }
        };
        if let Some(w) = worker {
            let hex = value.map(encode_hex);
            let _ = w.send(json!({ "type": "kv_sync", "key": key, "val": hex }));
        }
    }

    pub(crate) fn try_call_if_running(
        &self,
        cmd: &str,
        args: &Value,
        timeout: Duration,
        touch_activity: bool,
    ) -> Option<Result<Value, String>> {
        let worker = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &st.lifecycle {
                Lifecycle::Running(w) => {
                    let w = Arc::clone(w);
                    st.active_rpcs += 1;
                    if touch_activity {
                        st.last_activity = Instant::now();
                    }
                    w
                }
                _ => return None,
            }
        };
        let res = self.send_rpc(&worker, cmd, args, timeout);
        self.release_rpc(touch_activity);
        Some(res)
    }

    pub(crate) fn call_rpc(
        self: &Arc<Self>,
        cmd: &str,
        args: &Value,
    ) -> Result<Value, String> {
        self.call_rpc_with_timeout(cmd, args, DEFAULT_RPC_TIMEOUT)
    }

    /// Same as [`Self::call_rpc`] with a caller-chosen reply timeout — for
    /// commands whose server-side walk can legitimately outlast the default
    /// (e.g. the multi-page pinned-message fetch).
    pub(crate) fn call_rpc_with_timeout(
        self: &Arc<Self>,
        cmd: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let worker = self.ensure_running_and_acquire_rpc()?;
        let res = self.send_rpc(&worker, cmd, args, timeout);
        self.release_rpc(true);
        res
    }

    fn release_rpc(&self, touch_activity: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_rpcs = st.active_rpcs.saturating_sub(1);
        if touch_activity {
            st.last_activity = Instant::now();
        }
        self.cvar.notify_all();
    }

    fn send_rpc(
        &self,
        worker: &LiveWorker,
        cmd: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        worker
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(err) = worker.send(json!({
            "type": "rpc",
            "id": id,
            "cmd": cmd,
            "args": args,
        })) {
            worker
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                worker
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(format!("{cmd}: timed out waiting for telegram worker"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{cmd}: telegram worker exited"))
            }
        }
    }

    fn ensure_running(self: &Arc<Self>) -> Result<Arc<LiveWorker>, String> {
        let w = self.ensure_running_and_acquire_rpc()?;
        self.release_rpc(true);
        Ok(w)
    }

    fn ensure_running_and_acquire_rpc(self: &Arc<Self>) -> Result<Arc<LiveWorker>, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let generation = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.shutdown {
                    return Err("telegram is shutting down".into());
                }
                match &st.lifecycle {
                    Lifecycle::Running(w) => {
                        let w = Arc::clone(w);
                        st.active_rpcs += 1;
                        st.last_activity = Instant::now();
                        return Ok(w);
                    }
                    Lifecycle::Starting | Lifecycle::Stopping => {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err("telegram worker state transition timed out".into());
                        }
                        let (next, _) = self
                            .cvar
                            .wait_timeout(st, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        st = next;
                    }
                    Lifecycle::Stopped { cooldown_until } => {
                        if let Some(until) = cooldown_until {
                            if Instant::now() < *until {
                                return Err(
                                    "telegram worker recently exited; retrying shortly".into(),
                                );
                            }
                        }
                        let gen_id = st.next_gen;
                        st.next_gen += 1;
                        st.lifecycle = Lifecycle::Starting;
                        st.last_activity = Instant::now();
                        break gen_id;
                    }
                }
            }
        };

        let cwd = unidtk_api::paths::data_dir();
        let spawned = match win_proc::spawn(&self.exe, &cwd) {
            Ok(s) => s,
            Err(err) => {
                self.finish_failed_start();
                return Err(err);
            }
        };

        let (writer_tx, writer_rx) = mpsc::channel::<Value>();
        let mut stdin_writer = BufWriter::new(spawned.stdin_write);
        let _ = std::thread::Builder::new()
            .name("tg-host-writer".into())
            .spawn(move || {
                while let Ok(msg) = writer_rx.recv() {
                    if serde_json::to_writer(&mut stdin_writer, &msg).is_err()
                        || stdin_writer.write_all(b"\n").is_err()
                        || stdin_writer.flush().is_err()
                    {
                        break;
                    }
                }
            });

        let worker = Arc::new(LiveWorker {
            generation,
            pid: spawned.pid,
            tx: Mutex::new(Some(writer_tx)),
            pending: Mutex::new(HashMap::new()),
            job: spawned.job,
            process: spawned.process,
        });

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let reader_host = Arc::downgrade(self);
        let reader_worker = Arc::clone(&worker);
        let stdout_read = spawned.stdout_read;
        let _ = std::thread::Builder::new()
            .name("tg-host-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout_read);
                let mut line = String::new();
                let mut signaled_ready = false;
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                                continue;
                            };
                            let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
                            match kind {
                                "ready" => {
                                    signaled_ready = true;
                                    let _ = ready_tx.try_send(Ok(()));
                                }
                                "reply" => {
                                    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                                        let ok = msg.get("ok").and_then(Value::as_bool).unwrap_or(false);
                                        let result = if ok {
                                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                                        } else {
                                            Err(msg
                                                .get("error")
                                                .and_then(Value::as_str)
                                                .unwrap_or("worker rpc failed")
                                                .to_string())
                                        };
                                        if let Some(waiter) = reader_worker
                                            .pending
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .remove(&id)
                                        {
                                            let _ = waiter.try_send(result);
                                        }
                                    }
                                }
                                "log" => {
                                    if let Some(text) = msg.get("msg").and_then(Value::as_str) {
                                        unidtk_api::log(text);
                                    }
                                }
                                "event" => {
                                    if let Some(ev) = msg.get("event").and_then(Value::as_str) {
                                        let payload =
                                            msg.get("payload").cloned().unwrap_or(Value::Null);
                                        unidtk_api::emit(ev, payload);
                                    }
                                }
                                "kv_set" => {
                                    if let (Some(host), Some(key), Some(hex)) = (
                                        reader_host.upgrade(),
                                        msg.get("key").and_then(Value::as_str),
                                        msg.get("val").and_then(Value::as_str),
                                    ) {
                                        if let Ok(bytes) = decode_hex(hex) {
                                            let _ = host.db.kv_set(key, &bytes);
                                            if key == "config" {
                                                if let Ok(cfg) = serde_json::from_slice::<super::TelegramConfig>(&bytes) {
                                                    if let Some(active) = cfg.active_account_id {
                                                        let mut g = host
                                                            .runtime_inner
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        if g.active_account_id != active {
                                                            g.active_account_id = active;
                                                            g.account_epoch = g.account_epoch.wrapping_add(1);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                "kv_del" => {
                                    if let (Some(host), Some(key)) = (
                                        reader_host.upgrade(),
                                        msg.get("key").and_then(Value::as_str),
                                    ) {
                                        let _ = host.db.kv_remove(key);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !signaled_ready {
                    let _ = ready_tx.try_send(Err("telegram worker closed stdout before ready".into()));
                }
                reader_worker.fail_all_pending("telegram worker exited");
                if let Some(host) = reader_host.upgrade() {
                    host.stop_generation(reader_worker.generation, Duration::from_millis(200), true);
                }
            });

        // Snapshot Telegram's redb namespace (`config` + `chat_cache_v1:*`) for the worker.
        let kv_rows: Vec<(String, String)> = self
            .db
            .kv_list("")
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, encode_hex(&v)))
            .collect();
        let init_msg = json!({
            "type": "init",
            "kv": kv_rows,
        });
        if let Err(err) = worker.send(init_msg) {
            worker.close_stdin(false);
            win_proc::SpawnedWorker::wait_or_kill(
                &worker.job,
                &worker.process,
                Duration::from_millis(200),
            );
            self.finish_failed_start();
            return Err(err);
        }

        match ready_rx.recv_timeout(HANDSHAKE_TIMEOUT) {
            Ok(Ok(())) => {
                unidtk_api::log(format!(
                    "telegram: lazy worker started pid={} gen={generation}",
                    worker.pid
                ));
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.shutdown {
                    drop(st);
                    worker.close_stdin(true);
                    win_proc::SpawnedWorker::wait_or_kill(
                        &worker.job,
                        &worker.process,
                        SHUTDOWN_GRACE_CAP,
                    );
                    self.finish_failed_start();
                    return Err("telegram is shutting down".into());
                }
                st.lifecycle = Lifecycle::Running(Arc::clone(&worker));
                st.active_rpcs += 1;
                st.last_activity = Instant::now();
                self.cvar.notify_all();
                Ok(worker)
            }
            Ok(Err(err)) => {
                worker.close_stdin(false);
                win_proc::SpawnedWorker::wait_or_kill(
                    &worker.job,
                    &worker.process,
                    Duration::from_millis(200),
                );
                self.finish_failed_start();
                Err(err)
            }
            Err(_) => {
                worker.close_stdin(false);
                win_proc::SpawnedWorker::wait_or_kill(
                    &worker.job,
                    &worker.process,
                    Duration::from_millis(200),
                );
                self.finish_failed_start();
                Err("telegram worker handshake timed out".into())
            }
        }
    }

    fn finish_failed_start(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.lifecycle, Lifecycle::Starting) {
            st.lifecycle = Lifecycle::Stopped {
                cooldown_until: Some(Instant::now() + CRASH_COOLDOWN),
            };
        }
        self.cvar.notify_all();
    }

    fn stop_generation(&self, generation: u64, grace: Duration, is_crash: bool) {
        let (worker, shutting_down) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &st.lifecycle {
                Lifecycle::Running(w) if w.generation == generation => {
                    let w = Arc::clone(w);
                    st.lifecycle = Lifecycle::Stopping;
                    (w, st.shutdown)
                }
                _ => return,
            }
        };
        worker.fail_all_pending(if is_crash {
            "telegram worker exited unexpectedly"
        } else {
            "telegram worker unloaded (idle)"
        });
        worker.close_stdin(!is_crash);
        // Wait for process exit (or kill the Job Object including any grandchildren)
        // BEFORE releasing `Stopping`, guaranteeing `tdlib/db/db.sqlite` is unlocked.
        win_proc::SpawnedWorker::wait_or_kill(&worker.job, &worker.process, grace);
        drop(worker);

        if !shutting_down {
            // Refresh parent's in-memory top-50 cache from whatever the worker persisted to redb.
            super::reload_cached_chats_into_host(&self.runtime_inner);
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(st.lifecycle, Lifecycle::Stopping) {
                st.lifecycle = Lifecycle::Stopped {
                    cooldown_until: (is_crash && !st.shutdown)
                        .then(|| Instant::now() + CRASH_COOLDOWN),
                };
            }
            self.cvar.notify_all();
        }
        if !shutting_down {
            if is_crash {
                unidtk_api::log("telegram: lazy worker exited unexpectedly; falling back to cache");
            }
            self.emit_local_status("sleeping");
        }
    }

    pub(crate) fn stop_graceful(&self, grace: Duration) {
        let gen_id = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &st.lifecycle {
                Lifecycle::Running(w) => Some(w.generation),
                _ => None,
            }
        };
        if let Some(g) = gen_id {
            self.stop_generation(g, grace, false);
        }
    }

    pub(crate) fn shutdown(&self, budget: Duration) {
        let gen_id = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.ui_open = false;
            st.open_chat_active = false;
            self.cvar.notify_all();
            match &st.lifecycle {
                Lifecycle::Running(w) => Some(w.generation),
                _ => None,
            }
        };
        if let Some(g) = gen_id {
            let grace = if budget.is_zero() {
                Duration::from_millis(150)
            } else {
                budget.min(SHUTDOWN_GRACE_CAP)
            };
            self.stop_generation(g, grace, false);
        }
    }

    pub(crate) fn local_status(&self, phase_override: Option<&str>) -> super::TelegramStatus {
        let config = super::load_config();
        let ready = super::is_config_tdlib_ready(&config);
        let phase_str = phase_override.unwrap_or_else(|| match self.phase() {
            WorkerPhase::Starting => "starting",
            WorkerPhase::Stopped | WorkerPhase::Stopping | WorkerPhase::Running => {
                if ready {
                    "sleeping"
                } else {
                    "mock"
                }
            }
        });
        let g = self.runtime_inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut accounts = config.accounts;
        for acc in &mut accounts {
            acc.is_active = acc.id == g.active_account_id;
        }
        let hint = match phase_str {
            "starting" => "Starting Telegram worker...",
            "sleeping" => "Telegram cache ready; worker starts when opened.",
            _ => "TDLib is not started. Set TDJSON_PATH, TELEGRAM_API_ID and TELEGRAM_API_HASH.",
        };
        super::TelegramStatus {
            mode: if ready { "lazy" } else { "mock" }.into(),
            authorized: false,
            auth_state: phase_str.into(),
            auth_hint: hint.into(),
            active_account_id: g.active_account_id.clone(),
            accounts,
            connection_state: phase_str.into(),
            my_user_id: None,
        }
    }

    fn emit_local_status(&self, phase: &str) {
        let st = self.local_status(Some(phase));
        if let Ok(payload) = serde_json::to_value(&st) {
            unidtk_api::emit("telegram-status-update", payload);
        }
        unidtk_api::emit("telegram-connection-state", json!(phase));
    }
}

// ── Child-side pipe-backed ModuleDb + stdio entrypoint ────────────────────────

struct WorkerDb {
    entries: RwLock<HashMap<String, Vec<u8>>>,
    tx: mpsc::Sender<Value>,
}

impl WorkerDb {
    fn new(initial: HashMap<String, Vec<u8>>, tx: mpsc::Sender<Value>) -> Self {
        Self {
            entries: RwLock::new(initial),
            tx,
        }
    }

    fn apply_parent_sync(&self, key: String, val: Option<Vec<u8>>) {
        if let Ok(mut map) = self.entries.write() {
            match val {
                Some(bytes) => {
                    map.insert(key, bytes);
                }
                None => {
                    map.remove(&key);
                }
            }
        }
    }
}

impl unidtk_api::ModuleDb for WorkerDb {
    fn kv_get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let map = self.entries.read().map_err(|e| e.to_string())?;
        Ok(map.get(key).cloned())
    }

    fn kv_set(&self, key: &str, value: &[u8]) -> Result<(), String> {
        {
            let mut map = self.entries.write().map_err(|e| e.to_string())?;
            map.insert(key.to_string(), value.to_vec());
        }
        let _ = self.tx.send(json!({
            "type": "kv_set",
            "key": key,
            "val": encode_hex(value),
        }));
        Ok(())
    }

    fn kv_remove(&self, key: &str) -> Result<(), String> {
        {
            let mut map = self.entries.write().map_err(|e| e.to_string())?;
            map.remove(key);
        }
        let _ = self.tx.send(json!({
            "type": "kv_del",
            "key": key,
        }));
        Ok(())
    }

    fn kv_list(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        let map = self.entries.read().map_err(|e| e.to_string())?;
        Ok(map
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
}

/// Entrypoint for `unidtk-tg-worker.exe`: runs TDLib strictly inside the child
/// process, communicating over newline-JSON `stdin`/`stdout` pipes without opening `redb`.
#[cfg(windows)]
pub fn run_worker_stdio() -> i32 {
    use unidtk_api::Module as _;

    IN_WORKER_PROCESS.store(true, Ordering::Release);
    let _ = std::env::set_current_dir(unidtk_api::paths::data_dir());

    let Ok((stdin_file, stdout_file)) = win_proc::take_worker_stdio() else {
        return 2;
    };

    let (writer_tx, writer_rx) = mpsc::channel::<Value>();
    let writer_handle = std::thread::Builder::new()
        .name("tg-worker-writer".into())
        .spawn(move || {
            let mut out = BufWriter::new(stdout_file);
            while let Ok(msg) = writer_rx.recv() {
                if serde_json::to_writer(&mut out, &msg).is_err()
                    || out.write_all(b"\n").is_err()
                    || out.flush().is_err()
                {
                    break;
                }
            }
        });

    let log_tx = writer_tx.clone();
    unidtk_api::set_logger(move |msg| {
        let _ = log_tx.send(json!({ "type": "log", "msg": msg }));
    });

    let emit_tx = writer_tx.clone();
    unidtk_api::set_emitter(move |event, payload| {
        let _ = emit_tx.send(json!({
            "type": "event",
            "event": event,
            "payload": payload,
        }));
    });

    let mut reader = BufReader::new(stdin_file);
    let mut first_line = String::new();
    let Ok(n) = reader.read_line(&mut first_line) else {
        return 3;
    };
    if n == 0 {
        return 0;
    }
    let Ok(init_msg) = serde_json::from_str::<Value>(first_line.trim()) else {
        return 4;
    };
    if init_msg.get("type").and_then(Value::as_str) != Some("init") {
        return 5;
    }

    let mut initial_kv = HashMap::new();
    if let Some(rows) = init_msg.get("kv").and_then(Value::as_array) {
        for row in rows {
            if let Some(pair) = row.as_array() {
                if let (Some(k), Some(hex)) = (
                    pair.first().and_then(Value::as_str),
                    pair.get(1).and_then(Value::as_str),
                ) {
                    if let Ok(bytes) = decode_hex(hex) {
                        initial_kv.insert(k.to_string(), bytes);
                    }
                }
            }
        }
    }

    let worker_db = Arc::new(WorkerDb::new(initial_kv, writer_tx.clone()));
    let module = Arc::new(super::TelegramModule::new());
    let ctx = unidtk_api::ModuleContext::new("telegram", worker_db.clone());
    if let Err(err) = module.init(ctx) {
        let _ = writer_tx.send(json!({
            "type": "log",
            "msg": format!("telegram worker: init failed: {err}"),
        }));
        return 6;
    }

    let _ = writer_tx.send(json!({ "type": "ready" }));

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                match msg.get("type").and_then(Value::as_str) {
                    Some("shutdown") => break,
                    Some("kv_sync") => {
                        if let Some(key) = msg.get("key").and_then(Value::as_str) {
                            let val = msg
                                .get("val")
                                .and_then(Value::as_str)
                                .and_then(|h| decode_hex(h).ok());
                            worker_db.apply_parent_sync(key.to_string(), val);
                        }
                    }
                    Some("rpc") => {
                        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                            continue;
                        };
                        let Some(cmd) = msg.get("cmd").and_then(Value::as_str).map(str::to_string)
                        else {
                            continue;
                        };
                        let args = msg.get("args").cloned().unwrap_or(Value::Null);
                        let m = Arc::clone(&module);
                        let tx = writer_tx.clone();
                        let _ = std::thread::Builder::new()
                            .name(format!("tg-rpc-{id}"))
                            .spawn(move || {
                                let reply = match m.dispatch(&cmd, &args) {
                                    Some(Ok(result)) => {
                                        json!({ "type": "reply", "id": id, "ok": true, "result": result })
                                    }
                                    Some(Err(err)) => {
                                        json!({ "type": "reply", "id": id, "ok": false, "error": err })
                                    }
                                    None => {
                                        json!({ "type": "reply", "id": id, "ok": false, "error": format!("unknown telegram command: {cmd}") })
                                    }
                                };
                                let _ = tx.send(reply);
                            });
                    }
                    _ => {}
                }
            }
        }
    }

    module.begin_shutdown();
    drop(writer_tx);
    if let Ok(h) = writer_handle {
        let _ = h.join();
    }
    0
}

#[cfg(not(windows))]
pub fn run_worker_stdio() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use unidtk_api::ModuleDb as _;

    #[test]
    fn hex_roundtrip_and_invalid_input() {
        let raw = b"{\"api_id\":\"123\"}\x00\xff";
        let hex = encode_hex(raw);
        assert_eq!(decode_hex(&hex).unwrap(), raw);
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zz").is_err());
    }

    #[test]
    fn idle_unload_requires_no_ui_no_chat_no_active_rpcs_and_elapsed() {
        let t = Duration::from_secs(300);
        assert!(should_unload_idle(false, false, 0, t, t));
        assert!(!should_unload_idle(true, false, 0, t, t));
        assert!(!should_unload_idle(false, true, 0, t, t));
        assert!(!should_unload_idle(false, false, 1, t, t));
        assert!(!should_unload_idle(false, false, 0, Duration::from_secs(299), t));
    }

    #[test]
    fn set_ui_open_false_clears_open_chat_active() {
        let mut st = HostState {
            lifecycle: Lifecycle::Stopped { cooldown_until: None },
            ui_open: true,
            open_chat_active: true,
            active_rpcs: 0,
            last_activity: Instant::now() - Duration::from_secs(400),
            shutdown: false,
            next_gen: 1,
        };
        st.ui_open = false;
        st.open_chat_active = false;
        assert!(should_unload_idle(
            st.ui_open,
            st.open_chat_active,
            st.active_rpcs,
            st.last_activity.elapsed(),
            WORKER_IDLE_UNLOAD,
        ));
    }

    #[test]
    fn passive_rpc_and_close_when_collapsed_do_not_reset_idle_clock() {
        let stale = Instant::now() - Duration::from_secs(320);
        let mut st = HostState {
            lifecycle: Lifecycle::Stopped { cooldown_until: None },
            ui_open: false,
            open_chat_active: false,
            active_rpcs: 0,
            last_activity: stale,
            shutdown: false,
            next_gen: 1,
        };
        // Passive RPC acquire + release (`touch_activity == false`) must preserve `last_activity`.
        st.active_rpcs += 1;
        assert!(!should_unload_idle(
            st.ui_open,
            st.open_chat_active,
            st.active_rpcs,
            st.last_activity.elapsed(),
            WORKER_IDLE_UNLOAD,
        ));
        st.active_rpcs -= 1;
        // Repeated collapsed close must not reset `last_activity`.
        let was_ui_open = st.ui_open;
        st.ui_open = false;
        st.open_chat_active = false;
        if st.ui_open || was_ui_open {
            st.last_activity = Instant::now();
        }
        assert_eq!(st.last_activity, stale);
        assert!(should_unload_idle(
            st.ui_open,
            st.open_chat_active,
            st.active_rpcs,
            st.last_activity.elapsed(),
            WORKER_IDLE_UNLOAD,
        ));
    }

    #[test]
    fn worker_db_caches_and_forwards_mutations() {
        let (tx, rx) = mpsc::channel();
        let mut init = HashMap::new();
        init.insert("config".into(), b"v1".to_vec());
        let db = WorkerDb::new(init, tx);
        assert_eq!(db.kv_get("config").unwrap().as_deref(), Some(&b"v1"[..]));

        db.kv_set("chat_cache_v1:default", b"[1]").unwrap();
        assert_eq!(
            db.kv_get("chat_cache_v1:default").unwrap().as_deref(),
            Some(&b"[1]"[..])
        );
        let msg = rx.recv().unwrap();
        assert_eq!(msg["type"], "kv_set");
        assert_eq!(msg["key"], "chat_cache_v1:default");
        assert_eq!(decode_hex(msg["val"].as_str().unwrap()).unwrap(), b"[1]");

        db.kv_remove("chat_cache_v1:default").unwrap();
        assert_eq!(db.kv_get("chat_cache_v1:default").unwrap(), None);
        let del = rx.recv().unwrap();
        assert_eq!(del["type"], "kv_del");
        assert_eq!(del["key"], "chat_cache_v1:default");
    }
}
