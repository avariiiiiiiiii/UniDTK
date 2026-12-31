//! Native desktop host lifecycle supervisor (`unidtk-desktop.exe`).
//!
//! Spawns the native Rune host inside an explicit Win32 Job Object
//! (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
//! exposing only the anonymous stdin control pipe. Closing stdin triggers a
//! graceful exit even under `WM_ENDSESSION`; closing the job guarantees no
//! orphan host outlives a kernel crash.

use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, SetHandleInformation, DUPLICATE_SAME_ACCESS, HANDLE,
    HANDLE_FLAG_INHERIT,
};
#[cfg(test)]
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT,
    INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

const STOP_WAIT_BUDGET: Duration = Duration::from_secs(2);
const STABLE_UPTIME_FOR_BACKOFF_RESET: Duration = Duration::from_secs(30);
/// Crashes in a row, each before `STABLE_UPTIME_FOR_BACKOFF_RESET`, after which the supervisor
/// stops restarting the host and the desk goes back to the page.
const CRASHES_BEFORE_FALLBACK: u32 = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlMessage {
    Start {
        generation: u64,
        instance_nonce: String,
        ws_port: Option<u16>,
        ws_token: Option<String>,
    },
    TaskbarCreated,
    DisplayChanged,
    Show,
    Stop,
    InjectKey {
        generation: u64,
        /// The kernel's input generation at the moment the key was sent: a key queued
        /// before the user left the desk carries an older one than the `FocusLost` the
        /// host receives first, and the host drops it.
        #[serde(default)]
        input_generation: u64,
        vk: u32,
        scan_code: u32,
        extended: bool,
        pressed: bool,
        repeat: bool,
        shift: bool,
        ctrl: bool,
        alt: bool,
        win: bool,
        text: Option<String>,
        key_base: Option<char>,
    },
    FocusLost {
        generation: u64,
        /// See `InjectKey::input_generation`: keys stamped below it never reach the desk.
        #[serde(default)]
        input_generation: u64,
    },
    /// A button went down on the desktop outside the host's region: the host closes its top
    /// surface, as the page closes one on an outside pointerdown. The host cannot see such a
    /// press itself, because the region sends it to whatever lies under it.
    PointerOutside {
        generation: u64,
    },
    /// Wheel travel over the host's region, in the host window's client pixels. The window never
    /// receives a real wheel (it is a child of the desktop), so the kernel's `WH_MOUSE_LL` hook
    /// forwards it, as it forwards one to the page's `wallpaper-wheel`.
    Wheel {
        generation: u64,
        x: i32,
        y: i32,
        delta: i32,
        /// The travel is a touchpad's (`touchpad.rs`), which follows the system's scroll
        /// direction, not a wheel's.
        touchpad: bool,
    },
}

pub fn encode_control(msg: &ControlMessage) -> Result<String, String> {
    serde_json::to_string(msg).map_err(|e| format!("encode control: {e}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostStatus {
    pub pid: Option<u32>,
    pub generation: u64,
    pub running: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostRuntimeSnapshot {
    pub pid: Option<u32>,
    pub generation: u64,
    pub inspector_port: Option<u16>,
    pub attached: bool,
    pub ready: bool,
}

#[derive(Debug, Default)]
pub struct HostRuntimeTracker {
    pid: Option<u32>,
    generation: u64,
    instance_nonce: String,
    inspector_port: Option<u16>,
    attached: bool,
    ready: bool,
}

impl HostRuntimeTracker {
    pub fn begin_generation(&mut self, pid: u32, generation: u64, instance_nonce: String) {
        self.pid = Some(pid);
        self.generation = generation;
        self.instance_nonce = instance_nonce;
        self.inspector_port = None;
        self.attached = false;
        self.ready = false;
    }

    pub fn register(
        &mut self,
        pid: u32,
        generation: u64,
        instance_nonce: &str,
        inspector_port: u16,
        attached: bool,
        ready: bool,
    ) -> Result<(), String> {
        if self.pid != Some(pid) {
            return Err("host_register pid does not match active host".into());
        }
        if self.generation != generation {
            return Err("host_register generation does not match active host".into());
        }
        if self.instance_nonce.is_empty() || self.instance_nonce != instance_nonce {
            return Err("host_register instanceNonce invalid".into());
        }
        self.inspector_port = Some(inspector_port);
        self.attached = attached;
        self.ready = ready;
        Ok(())
    }

    pub fn clear_generation(&mut self, generation: u64) {
        if self.generation == generation {
            self.pid = None;
            self.instance_nonce.clear();
            self.inspector_port = None;
            self.attached = false;
            self.ready = false;
        }
    }

    pub fn snapshot(&self) -> HostRuntimeSnapshot {
        HostRuntimeSnapshot {
            pid: self.pid,
            generation: self.generation,
            inspector_port: self.inspector_port,
            attached: self.attached,
            ready: self.ready,
        }
    }
}

pub struct OwnedHandle(HANDLE);
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn duplicate(&self) -> Result<Self, String> {
        let mut dup = HANDLE::default();
        unsafe {
            let cur = GetCurrentProcess();
            DuplicateHandle(cur, self.0, cur, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
                .map_err(|e| format!("DuplicateHandle: {e}"))?;
        }
        Ok(Self(dup))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct AttrList {
    _backing: Vec<u64>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl AttrList {
    fn for_handle(handle: &HANDLE) -> Result<Self, String> {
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
            return Err("InitializeProcThreadAttributeList returned zero size".into());
        }
        let mut backing = vec![0u64; size.div_ceil(size_of::<u64>())];
        let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(backing.as_mut_ptr() as *mut c_void);
        unsafe {
            InitializeProcThreadAttributeList(ptr, 1, 0, &mut size)
                .map_err(|e| format!("InitializeProcThreadAttributeList: {e}"))?;
        }
        let list = Self {
            _backing: backing,
            ptr,
        };
        unsafe {
            UpdateProcThreadAttribute(
                list.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handle as *const HANDLE as *const c_void),
                size_of::<HANDLE>(),
                None,
                None,
            )
            .map_err(|e| format!("UpdateProcThreadAttribute: {e}"))?;
        }
        Ok(list)
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

pub struct HostProcess {
    pub pid: u32,
    pub generation: u64,
    pub instance_nonce: String,
    stdin_write: Option<File>,
    job: Option<OwnedHandle>,
    process: OwnedHandle,
}

impl HostProcess {
    pub fn write_control(&mut self, msg: &ControlMessage) -> Result<(), String> {
        let Some(pipe) = self.stdin_write.as_mut() else {
            return Err("host stdin pipe already closed".into());
        };
        let line = encode_control(msg)?;
        writeln!(pipe, "{line}").map_err(|e| format!("write host control: {e}"))?;
        pipe.flush()
            .map_err(|e| format!("flush host control: {e}"))?;
        Ok(())
    }

    pub fn close_stdin(&mut self) {
        drop(self.stdin_write.take());
    }

    pub fn duplicate_process_handle(&self) -> Result<OwnedHandle, String> {
        self.process.duplicate()
    }

    #[cfg(test)]
    pub fn wait_exit(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
        unsafe { WaitForSingleObject(self.process.raw(), ms) == WAIT_OBJECT_0 }
    }

    pub fn terminate_job(&self) {
        if let Some(job) = self.job.as_ref() {
            unsafe {
                let _ = TerminateJobObject(job.raw(), 1);
            }
        }
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        self.close_stdin();
        drop(self.job.take());
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn build_command_line(exe: &Path, args: &[&str]) -> Vec<u16> {
    let mut cmd = String::with_capacity(128);
    cmd.push('"');
    cmd.push_str(&exe.to_string_lossy());
    cmd.push('"');
    for arg in args {
        cmd.push(' ');
        if arg.contains(' ') || arg.is_empty() {
            cmd.push('"');
            cmd.push_str(arg);
            cmd.push('"');
        } else {
            cmd.push_str(arg);
        }
    }
    wide_null(&cmd)
}

pub fn sibling_host_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "current_exe has no parent directory".to_string())?;
    Ok(dir.join("unidtk-desktop.exe"))
}

static GENERATION: AtomicU64 = AtomicU64::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

pub fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

pub fn new_nonce() -> String {
    crate::ws::new_token()
}

/// Spawns `exe` inside a fresh Win32 Job Object (`KILL_ON_JOB_CLOSE`), exposing
/// strictly the anonymous stdin read pipe via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
pub fn spawn_in_job(exe: &Path, args: &[&str]) -> Result<HostProcess, String> {
    static SPAWN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = SPAWN_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|e| format!("spawn lock: {e}"))?;

    let mut read_raw = HANDLE::default();
    let mut write_raw = HANDLE::default();
    unsafe {
        CreatePipe(&mut read_raw, &mut write_raw, None, 0)
            .map_err(|e| format!("CreatePipe: {e}"))?;
    }
    let read_pipe = OwnedHandle(read_raw);
    let write_pipe = unsafe { File::from_raw_handle(write_raw.0) };

    unsafe {
        SetHandleInformation(
            read_pipe.raw(),
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAG_INHERIT,
        )
        .map_err(|e| format!("SetHandleInformation: {e}"))?;
    }

    let read_handle = read_pipe.raw();
    let attr_list = AttrList::for_handle(&read_handle)?;

    let job_raw =
        unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|e| format!("CreateJobObjectW: {e}"))?;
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
            hStdInput: read_handle,
            ..Default::default()
        },
        lpAttributeList: attr_list.ptr,
    };

    let exe_w = wide_null(&exe.to_string_lossy());
    let mut cmd_w = build_command_line(exe, args);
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
            PCWSTR::null(),
            &si.StartupInfo,
            &mut pi,
        )
        .map_err(|e| format!("CreateProcessW({}): {e}", exe.display()))?;
    }

    let proc_handle = OwnedHandle(pi.hProcess);
    let thread_handle = OwnedHandle(pi.hThread);
    // Parent closes its copy of the read pipe now that the child owns its duplicate.
    drop(read_pipe);

    unsafe {
        AssignProcessToJobObject(job.raw(), proc_handle.raw())
            .map_err(|e| format!("AssignProcessToJobObject: {e}"))?;
        if ResumeThread(thread_handle.raw()) == u32::MAX {
            return Err("ResumeThread failed".into());
        }
    }
    drop(thread_handle);

    Ok(HostProcess {
        pid: pi.dwProcessId,
        generation: next_generation(),
        instance_nonce: new_nonce(),
        stdin_write: Some(write_pipe),
        job: Some(job),
        process: proc_handle,
    })
}

struct SupervisorState {
    desired_running: bool,
    shutting_down: bool,
    ws_port: Option<u16>,
    ws_token: Option<String>,
    active: Option<HostProcess>,
    start_sent: bool,
    prewarming: bool,
    start_requested: bool,
    restart_attempts: u32,
}

impl Default for SupervisorState {
    fn default() -> Self {
        Self {
            desired_running: false,
            shutting_down: false,
            ws_port: None,
            ws_token: None,
            active: None,
            start_sent: false,
            prewarming: false,
            start_requested: false,
            restart_attempts: 0,
        }
    }
}

struct Supervisor {
    state: Mutex<SupervisorState>,
    runtime: Mutex<HostRuntimeTracker>,
    exit_cv: Condvar,
    ready_cv: Condvar,
}

fn supervisor() -> &'static Arc<Supervisor> {
    static INSTANCE: OnceLock<Arc<Supervisor>> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        Arc::new(Supervisor {
            state: Mutex::new(SupervisorState::default()),
            runtime: Mutex::new(HostRuntimeTracker::default()),
            exit_cv: Condvar::new(),
            ready_cv: Condvar::new(),
        })
    })
}

fn spawn_and_watch(
    sup: &Arc<Supervisor>,
    start_payload: Option<(Option<u16>, Option<String>)>,
) -> Result<(u32, u64), String> {
    let exe = sibling_host_exe()?;
    if !exe.exists() {
        return Err(format!("native host binary missing at {}", exe.display()));
    }
    let mut child = spawn_in_job(&exe, &["--supervised"])?;
    let nonce = child.instance_nonce.clone();
    let pid = child.pid;
    let generation = child.generation;
    let wait_handle = child.duplicate_process_handle()?;
    let started_at = Instant::now();

    let start_sent = {
        let mut guard = sup.state.lock().map_err(|e| e.to_string())?;
        guard.prewarming = false;
        if guard.shutting_down || !guard.desired_running {
            child.terminate_job();
            sup.exit_cv.notify_all();
            return Err("host supervisor stopped during spawn".into());
        }
        let payload = start_payload.or_else(|| {
            if guard.start_requested {
                Some((guard.ws_port, guard.ws_token.clone()))
            } else {
                None
            }
        });
        let sent = if let Some((ws_port, ws_token)) = payload {
            let start_msg = ControlMessage::Start {
                generation,
                instance_nonce: nonce.clone(),
                ws_port,
                ws_token,
            };
            if let Err(err) = child.write_control(&start_msg) {
                child.terminate_job();
                sup.exit_cv.notify_all();
                return Err(err);
            }
            true
        } else {
            false
        };
        guard.active = Some(child);
        guard.start_sent = sent;
        if let Ok(mut rt) = sup.runtime.lock() {
            rt.begin_generation(pid, generation, nonce);
        }
        sup.exit_cv.notify_all();
        sent
    };
    crate::hotkeys::set_host_pid(pid);

    let sup_clone = sup.clone();
    std::thread::Builder::new()
        .name(format!("host-waiter-{generation}"))
        .spawn(move || {
            unsafe {
                let _ = WaitForSingleObject(wait_handle.raw(), INFINITE);
            }
            let mut code = 0u32;
            unsafe {
                let _ = GetExitCodeProcess(wait_handle.raw(), &mut code);
            }
            drop(wait_handle);
            crate::log_line(format!(
                "host_supervisor: gen={generation} pid={pid} exited code={code}"
            ));
            crate::hotkeys::clear_host_pid(pid);

            let should_restart = {
                let Ok(mut guard) = sup_clone.state.lock() else {
                    return;
                };
                let was_started = guard.start_sent;
                if guard.active.as_ref().is_some_and(|a| a.generation == generation) {
                    guard.active = None;
                    guard.start_sent = false;
                }
                if let Ok(mut rt) = sup_clone.runtime.lock() {
                    rt.clear_generation(generation);
                }
                sup_clone.exit_cv.notify_all();
                if !was_started || guard.shutting_down || STOPPING.load(Ordering::Acquire) || !guard.desired_running {
                    false
                } else {
                    if started_at.elapsed() >= STABLE_UPTIME_FOR_BACKOFF_RESET {
                        guard.restart_attempts = 0;
                    } else {
                        guard.restart_attempts = guard.restart_attempts.saturating_add(1);
                    }
                    true
                }
            };

            if !should_restart {
                return;
            }
            let attempts = sup_clone.state.lock().map(|g| g.restart_attempts).unwrap_or(0);
            if attempts >= CRASHES_BEFORE_FALLBACK {
                crate::log_line(format!(
                    "host_supervisor: native host exited {attempts} times in a row within {} s; throttling restarts to 5 s",
                    STABLE_UPTIME_FOR_BACKOFF_RESET.as_secs()
                ));
            }

            let delay_ms = {
                let guard = sup_clone.state.lock().ok();
                let exp = guard.map(|g| g.restart_attempts.saturating_sub(1).min(4)).unwrap_or(0);
                (500u64 << exp).min(5000)
            };
            if let Ok(guard) = sup_clone.state.lock() {
                let (wait_guard, _) = sup_clone
                    .exit_cv
                    .wait_timeout_while(guard, Duration::from_millis(delay_ms), |s| {
                        !s.shutting_down && s.desired_running
                    })
                    .unwrap_or_else(|e| e.into_inner());
                if wait_guard.shutting_down
                    || STOPPING.load(Ordering::Acquire)
                    || !wait_guard.desired_running
                    || wait_guard.active.is_some()
                {
                    return;
                }
                let ws_port = wait_guard.ws_port;
                let ws_token = wait_guard.ws_token.clone();
                drop(wait_guard);
                if let Err(err) = spawn_and_watch(&sup_clone, Some((ws_port, ws_token))) {
                    crate::log_line(format!("host_supervisor: restart failed: {err}"));
                }
            }
        })
        .map_err(|e| format!("spawn host-waiter: {e}"))?;

    crate::log_line(format!(
        "host_supervisor: {} unidtk-desktop pid={pid} gen={generation}",
        if start_sent { "started" } else { "prewarmed" }
    ));
    Ok((pid, generation))
}

/// Launches `unidtk-desktop.exe --supervised` on a dedicated background thread at
/// millisecond 0 of kernel startup so `CreateProcessW`, binary load, and DX12 GPU
/// init overlap completely with `redb` open, module init, and WS startup.
pub fn prewarm_host_async() {
    let sup = supervisor();
    {
        let Ok(mut guard) = sup.state.lock() else { return };
        if guard.shutting_down || guard.active.is_some() || guard.prewarming {
            return;
        }
        guard.desired_running = true;
        guard.prewarming = true;
        STOPPING.store(false, Ordering::Release);
    }
    let sup_clone = sup.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("host-prewarm".into())
        .spawn(move || {
            if let Err(err) = spawn_and_watch(&sup_clone, None) {
                if let Ok(mut guard) = sup_clone.state.lock() {
                    guard.prewarming = false;
                }
                sup_clone.exit_cv.notify_all();
                crate::log_line(format!("host_supervisor: async prewarm failed: {err}"));
            }
        })
    {
        if let Ok(mut guard) = sup.state.lock() {
            guard.prewarming = false;
        }
        crate::log_line(format!("host_supervisor: could not spawn prewarm thread: {err}"));
    }
}

pub fn start_host(ws_port: Option<u16>, ws_token: Option<String>) -> Result<(), String> {
    let sup = supervisor();
    let (ws_p, ws_t) = {
        let mut guard = sup.state.lock().map_err(|e| e.to_string())?;
        if guard.shutting_down {
            return Err("application is shutting down".into());
        }
        guard.desired_running = true;
        guard.start_requested = true;
        STOPPING.store(false, Ordering::Release);
        if ws_port.is_some() {
            guard.ws_port = ws_port;
        }
        if ws_token.is_some() {
            guard.ws_token = ws_token;
        }
        let ws_p = guard.ws_port;
        let ws_t = guard.ws_token.clone();
        if guard.active.is_some() && guard.start_sent {
            return Ok(());
        }
        if guard.prewarming && guard.active.is_none() {
            crate::log_line("host_supervisor: queued Start handshake for in-flight prewarm");
            return Ok(());
        }
        if let Some(active) = guard.active.as_mut() {
            let pid = active.pid;
            let generation = active.generation;
            let start_msg = ControlMessage::Start {
                generation,
                instance_nonce: active.instance_nonce.clone(),
                ws_port: ws_p,
                ws_token: ws_t.clone(),
            };
            match active.write_control(&start_msg) {
                Ok(()) => {
                    guard.start_sent = true;
                    drop(guard);
                    crate::log_line(format!(
                        "host_supervisor: started prewarmed unidtk-desktop pid={pid} gen={generation}"
                    ));
                    return Ok(());
                }
                Err(err) => {
                    crate::log_line(format!(
                        "host_supervisor: prewarmed host pipe failed ({err}), respawning"
                    ));
                    if let Some(stale) = guard.active.take() {
                        if let Ok(mut rt) = sup.runtime.lock() {
                            rt.clear_generation(stale.generation);
                        }
                        stale.terminate_job();
                    }
                    guard.start_sent = false;
                }
            }
        }
        (ws_p, ws_t)
    };
    spawn_and_watch(sup, Some((ws_p, ws_t))).map(|_| ())
}

pub fn send_control(msg: &ControlMessage) -> Result<(), String> {
    let sup = supervisor();
    let mut guard = sup.state.lock().map_err(|e| e.to_string())?;
    let Some(active) = guard.active.as_mut() else {
        return Err("native host is not running".into());
    };
    active.write_control(msg)
}

pub fn notify_taskbar_created() {
    if let Err(err) = send_control(&ControlMessage::TaskbarCreated) {
        crate::log_line(format!("host_supervisor: TaskbarCreated relay skipped: {err}"));
    }
}

pub fn notify_display_changed() {
    if let Err(err) = send_control(&ControlMessage::DisplayChanged) {
        crate::log_line(format!("host_supervisor: DisplayChanged relay skipped: {err}"));
    }
}

pub fn stop_host(wait: bool) {
    stop_internal(wait, false);
}

pub fn shutdown(wait: bool) {
    stop_internal(wait, true);
}

fn stop_internal(wait: bool, permanent: bool) {
    let sup = supervisor();
    {
        // Hold `sup.runtime` across store+notify so `wait_until_ready` cannot
        // observe `STOPPING == false` and miss the notification before sleeping.
        // Dropped before `sup.state.lock()` so lock ordering stays acyclic.
        let _rt = sup.runtime.lock();
        STOPPING.store(true, Ordering::Release);
        sup.ready_cv.notify_all();
    }
    let mut guard = match sup.state.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    guard.desired_running = false;
    if permanent {
        guard.shutting_down = true;
    }
    if let Some(active) = guard.active.as_mut() {
        let _ = active.write_control(&ControlMessage::Stop);
        active.close_stdin();
    }
    if !wait {
        let mut cleared_pid = None;
        if let Some(active) = guard.active.take() {
            guard.start_sent = false;
            cleared_pid = Some(active.pid);
            if let Ok(mut rt) = sup.runtime.lock() {
                rt.clear_generation(active.generation);
            }
            active.terminate_job();
        }
        sup.exit_cv.notify_all();
        if !permanent {
            STOPPING.store(false, Ordering::Release);
        }
        drop(guard);
        if let Some(pid) = cleared_pid {
            crate::hotkeys::clear_host_pid(pid);
        }
        return;
    }

    let deadline = Instant::now() + STOP_WAIT_BUDGET;
    let mut g = guard;
    while g.active.is_some() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        g = sup
            .exit_cv
            .wait_timeout(g, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    let mut cleared_pid = None;
    if let Some(active) = g.active.take() {
        g.start_sent = false;
        crate::log_line(format!(
            "host_supervisor: stop timed out for pid={}, terminating job",
            active.pid
        ));
        cleared_pid = Some(active.pid);
        if let Ok(mut rt) = sup.runtime.lock() {
            rt.clear_generation(active.generation);
        }
        active.terminate_job();
    }
    sup.exit_cv.notify_all();
    if !permanent {
        STOPPING.store(false, Ordering::Release);
    }
    drop(g);
    if let Some(pid) = cleared_pid {
        crate::hotkeys::clear_host_pid(pid);
    }
}

pub fn register_host(
    pid: u32,
    generation: u64,
    instance_nonce: &str,
    inspector_port: u16,
    attached: bool,
    ready: bool,
) -> Result<(), String> {
    let sup = supervisor();
    let res = {
        let mut rt = sup.runtime.lock().map_err(|e| e.to_string())?;
        rt.register(pid, generation, instance_nonce, inspector_port, attached, ready)
    };
    if res.is_ok() && ready {
        sup.ready_cv.notify_all();
    }
    res
}

/// Wait until the native desktop host reports `ready == true`, shutdown begins,
/// or `timeout` elapses. Returns `true` if the host is ready.
pub fn wait_until_ready(timeout: Duration) -> bool {
    let sup = supervisor();
    let deadline = Instant::now() + timeout;
    let Ok(mut rt) = sup.runtime.lock() else {
        return false;
    };
    loop {
        if rt.snapshot().ready {
            return true;
        }
        if STOPPING.load(Ordering::Acquire) {
            return false;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        rt = sup
            .ready_cv
            .wait_timeout(rt, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

pub fn runtime_snapshot() -> HostRuntimeSnapshot {
    supervisor()
        .runtime
        .lock()
        .map(|rt| rt.snapshot())
        .unwrap_or_default()
}

pub fn active_generation() -> Option<u64> {
    supervisor()
        .runtime
        .lock()
        .ok()
        .and_then(|rt| rt.pid.map(|_| rt.generation))
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    TEST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[allow(dead_code)]
pub fn status() -> HostStatus {
    let sup = supervisor();
    if let Ok(guard) = sup.state.lock() {
        if let Some(active) = guard.active.as_ref() {
            return HostStatus {
                pid: Some(active.pid),
                generation: active.generation,
                running: true,
            };
        }
    }
    HostStatus {
        pid: None,
        generation: GENERATION.load(Ordering::SeqCst),
        running: false,
    }
}

#[allow(dead_code)]
pub fn wait_for_exit(timeout: Duration) -> bool {
    let sup = supervisor();
    let Ok(mut guard) = sup.state.lock() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    while guard.active.is_some() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        guard = sup
            .exit_cv
            .wait_timeout(guard, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_messages_roundtrip_single_line_json() {
        let msg = ControlMessage::Start {
            generation: 3,
            instance_nonce: "deadbeef".into(),
            ws_port: Some(26555),
            ws_token: Some("tok-123".into()),
        };
        let encoded = encode_control(&msg).unwrap();
        assert!(!encoded.contains('\n'), "NDJSON control lines must be single-line");
        let decoded: ControlMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, msg);

        let tb = encode_control(&ControlMessage::TaskbarCreated).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlMessage>(&tb).unwrap(),
            ControlMessage::TaskbarCreated
        );
    }

    /// The host parses this exact line (`core/desktop/tests.rs`, `a_wheel_line_from_the_kernel_parses`).
    #[test]
    fn a_wheel_is_one_line_the_host_can_read() {
        let line = encode_control(&ControlMessage::Wheel { generation: 2, x: -40, y: 612, delta: -120, touchpad: true }).unwrap();
        assert_eq!(line, r#"{"cmd":"wheel","generation":2,"x":-40,"y":612,"delta":-120,"touchpad":true}"#);
    }

    #[test]
    fn display_changed_is_one_line_the_host_can_read() {
        let line = encode_control(&ControlMessage::DisplayChanged).unwrap();
        assert_eq!(line, r#"{"cmd":"display_changed"}"#);
    }

    #[test]
    fn spawn_in_job_closes_on_stdin_eof_and_kills_on_drop() {
        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());

        let mut child_eof = spawn_in_job(std::path::Path::new(&comspec), &["/C", "findstr", "."])
            .expect("spawn_in_job must launch subprocess inside JobObject");
        assert!(child_eof.pid > 0);
        child_eof.close_stdin();
        assert!(
            child_eof.wait_exit(Duration::from_secs(3)),
            "child waiting on stdin must exit cleanly after EOF"
        );
        drop(child_eof);

        let child_sleep = spawn_in_job(
            std::path::Path::new(&comspec),
            &["/C", "ping -n 30 127.0.0.1 >nul"],
        )
        .expect("spawn sleeping child in job");
        let proc_watch = child_sleep.duplicate_process_handle().unwrap();
        drop(child_sleep);
        let exited = unsafe { WaitForSingleObject(proc_watch.raw(), 3000) == WAIT_OBJECT_0 };
        assert!(exited, "JobObject KILL_ON_JOB_CLOSE must kill process on drop");
    }

    #[test]
    fn host_supervisor_register_verifies_nonce_generation_and_clears_on_exit() {
        let mut tracker = HostRuntimeTracker::default();
        tracker.begin_generation(4242, 7, "nonce-secret".into());
        assert_eq!(tracker.snapshot().pid, Some(4242));
        assert_eq!(tracker.snapshot().generation, 7);
        assert_eq!(tracker.snapshot().inspector_port, None);

        assert!(tracker.register(9999, 7, "nonce-secret", 51234, true, true).is_err());
        assert!(tracker.register(4242, 6, "nonce-secret", 51234, true, true).is_err());
        assert!(tracker.register(4242, 7, "wrong-nonce", 51234, true, true).is_err());

        tracker.register(4242, 7, "nonce-secret", 51234, true, true).expect("matching registration");
        let snap = tracker.snapshot();
        assert_eq!(snap.pid, Some(4242));
        assert_eq!(snap.generation, 7);
        assert_eq!(snap.inspector_port, Some(51234));
        assert!(snap.attached);
        assert!(snap.ready);

        tracker.clear_generation(7);
        let after = tracker.snapshot();
        assert_eq!(after.pid, None);
        assert_eq!(after.inspector_port, None);
        assert!(!after.attached);
        assert!(!after.ready);
        assert_eq!(after.generation, 7);
    }

    #[test]
    fn wait_until_ready_wakes_on_ready_registration() {
        let _guard = test_lock();
        STOPPING.store(false, Ordering::Release);
        let sup = supervisor();
        let gen = 9999;
        {
            let mut rt = sup.runtime.lock().unwrap();
            rt.begin_generation(98765, gen, "ready-nonce".into());
        }
        assert!(!wait_until_ready(Duration::from_millis(20)));

        let notifier = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            register_host(98765, gen, "ready-nonce", 50001, true, false).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            register_host(98765, gen, "ready-nonce", 50001, true, true).unwrap();
        });
        let started = Instant::now();
        assert!(wait_until_ready(Duration::from_secs(2)));
        assert!(started.elapsed() < Duration::from_secs(1));
        notifier.join().unwrap();

        if let Ok(mut rt) = sup.runtime.lock() {
            rt.clear_generation(gen);
        }
    }
}
