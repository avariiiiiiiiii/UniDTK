//! Active keyboard layout tracking for desktop typing (`r[kernel.no-blocking-main-thread]`).
//!
//! `unidtk-desktop` is an unactivated `WS_CHILD` of Explorer's `Progman`/`WorkerW`, so the
//! kernel's `WH_KEYBOARD_LL` hook translates keys with `ToUnicodeEx`. Relying only on
//! `GetKeyboardLayout(Progman)` goes stale whenever the user switches layouts in another
//! window or via `Win+Space`, while caching only foreign keypresses misses `Alt+Shift`,
//! `Ctrl+Shift`, `Win+Space`, and tray clicks on the desktop.
//!
//! A dedicated STA COM worker observes TSF (`ITfLangBarMgr` + `ITfLangBarEventSink`,
//! `ITfLanguageProfileNotifySink`) and `EVENT_SYSTEM_FOREGROUND`, publishing the resolved
//! `HKL` into lock-free atomics so the low-level keyboard hook never blocks on RPC/COM.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Once;

use windows::core::{implement, Interface, GUID};
use windows::Win32::Foundation::{BOOL, E_NOTIMPL, HMODULE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, HKL,
};
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, CLSID_TF_LangBarMgr, GUID_TFCAT_TIP_KEYBOARD,
    ITfInputProcessorProfileMgr, ITfInputProcessorProfiles, ITfLangBarEventSink,
    ITfLangBarEventSink_Impl, ITfLangBarMgr, ITfLanguageProfileNotifySink,
    ITfLanguageProfileNotifySink_Impl, ITfSource, TF_INPUTPROCESSORPROFILE,
    TF_PROFILETYPE_INPUTPROCESSOR, TF_PROFILETYPE_KEYBOARDLAYOUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, KillTimer,
    PostThreadMessageW, SetTimer, SystemParametersInfoW, TranslateMessage,
    EVENT_SYSTEM_FOREGROUND, MSG, SPI_GETTHREADLOCALINPUTSETTINGS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_QUIT, WM_TIMER,
};

const WM_APP_REFRESH: u32 = WM_APP + 0x21;
const RECHECK_FAST_MS: u32 = 25;
const RECHECK_SETTLE_MS: u32 = 100;

static START_ONCE: Once = Once::new();
static WORKER_TID: AtomicU32 = AtomicU32::new(0);
static REFRESH_QUEUED: AtomicBool = AtomicBool::new(false);

/// Latest resolved session/global HKL published by TSF, foreground transitions, or Progman deltas.
static ACTIVE_HKL: AtomicIsize = AtomicIsize::new(0);
/// Latest trustworthy layout for the desktop, via TSF or a direct Win32 change.
static DESKTOP_HKL: AtomicIsize = AtomicIsize::new(0);
/// Latest HKL observed directly via `GetKeyboardLayout` on a foreign foreground window.
static FOREIGN_HKL: AtomicIsize = AtomicIsize::new(0);
/// Previous `GetKeyboardLayout(progman_tid)` sample so direct `WM_INPUTLANGCHANGEREQUEST` updates
/// on the desktop are detected immediately even before the TSF worker wakes.
static LAST_PROGMAN_HKL: AtomicIsize = AtomicIsize::new(0);
/// Mirrors Windows `SPI_GETTHREADLOCALINPUTSETTINGS` ("different input method for each app window").
static PER_WINDOW_LAYOUT: AtomicBool = AtomicBool::new(false);

pub fn init() {
    START_ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("unidtk-layout".into())
            .spawn(run_watcher);
    });
}

pub fn shutdown() {
    let tid = WORKER_TID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        // SAFETY: `tid` is our own STA message-loop thread waiting inside `GetMessageW`.
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn is_per_window_layout() -> bool {
    PER_WINDOW_LAYOUT.load(Ordering::Acquire)
}

fn publish_active_hkl(hkl: isize, source: &str) {
    if hkl == 0 {
        return;
    }
    let prev = ACTIVE_HKL.swap(hkl, Ordering::AcqRel);
    if prev != hkl {
        crate::log_line(format!(
            "layout: active hkl 0x{prev:08X} -> 0x{hkl:08X} ({source})"
        ));
    }
}

/// Records an HKL directly observed from a foreign foreground thread.
pub fn note_foreign_hkl(hkl: isize) {
    if hkl == 0 {
        return;
    }
    FOREIGN_HKL.store(hkl, Ordering::Release);
    if !is_per_window_layout() {
        publish_active_hkl(hkl, "foreign");
    }
}

/// Schedules a non-blocking layout refresh on the background STA thread.
/// When `delayed_recheck` is true, also schedules short post-switch probes so asynchronous
/// `Win+Space` / `Alt+Shift` commits are picked up once Windows finishes the transition.
pub fn request_refresh(delayed_recheck: bool) {
    request_refresh_for_thread(0, delayed_recheck);
}

pub fn request_refresh_for_thread(tid_hint: u32, delayed_recheck: bool) {
    let tid = WORKER_TID.load(Ordering::Acquire);
    if tid == 0 {
        return;
    }
    if !delayed_recheck && REFRESH_QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: `tid` is our active STA message-loop thread; `PostThreadMessageW` never blocks.
    let ok = unsafe {
        PostThreadMessageW(
            tid,
            WM_APP_REFRESH,
            WPARAM(usize::from(delayed_recheck)),
            LPARAM(tid_hint as isize),
        )
        .is_ok()
    };
    if !ok && !delayed_recheck {
        REFRESH_QUEUED.store(false, Ordering::Release);
    }
}

// Both the hook and the watcher observe this HWND thread. A worker must not
// consume the delta without publishing it, or the hook will see only stale TSF.
fn note_desktop_sample(previous: &AtomicIsize, desktop: &AtomicIsize, hkl: isize) -> bool {
    if hkl == 0 { return false; }
    let old = previous.swap(hkl, Ordering::AcqRel);
    if old == 0 || old == hkl { return false; }
    desktop.store(hkl, Ordering::Release);
    true
}

fn observe_progman_hkl(hkl: isize, per_window: bool) -> bool {
    let changed = note_desktop_sample(&LAST_PROGMAN_HKL, &DESKTOP_HKL, hkl);
    if changed && !per_window {
        publish_active_hkl(hkl, "progman-delta");
    }
    changed
}

/// Resolves the HKL to use when translating keys over the desktop (`ForegroundClass::Desktop`).
/// Runs inside `WH_KEYBOARD_LL`: strictly lock-free and free of COM/RPC calls.
pub fn current_hkl_for_desktop(desktop_hwnd: HWND) -> HKL {
    // SAFETY: `GetWindowThreadProcessId` and `GetKeyboardLayout` read kernel window/thread state
    // without sending messages (`r[kernel.no-blocking-main-thread]`).
    let (progman_hkl, fallback_hkl) = unsafe {
        let tid = if HWND::is_invalid(&desktop_hwnd) {
            0
        } else {
            GetWindowThreadProcessId(desktop_hwnd, None)
        };
        let prog = if tid != 0 {
            GetKeyboardLayout(tid).0 as isize
        } else {
            0
        };
        let fallback = GetKeyboardLayout(0).0 as isize;
        (prog, fallback)
    };

    let progman_opt = nonzero(progman_hkl);
    let per_window = is_per_window_layout();
    let progman_changed = observe_progman_hkl(progman_hkl, per_window);

    let resolved = resolve_desktop_hkl(
        per_window,
        progman_opt,
        progman_changed,
        nonzero(DESKTOP_HKL.load(Ordering::Acquire)),
        nonzero(ACTIVE_HKL.load(Ordering::Acquire)),
        nonzero(FOREIGN_HKL.load(Ordering::Acquire)),
        fallback_hkl,
    );
    HKL(resolved as *mut _)
}

#[inline]
fn nonzero(raw: isize) -> Option<isize> {
    (raw != 0).then_some(raw)
}

/// Pure selection rule for desktop layout resolution.
pub(crate) fn resolve_desktop_hkl(
    per_window: bool,
    progman_hkl: Option<isize>,
    progman_changed: bool,
    tsf_desktop_hkl: Option<isize>,
    active_hkl: Option<isize>,
    foreign_hkl: Option<isize>,
    fallback_hkl: isize,
) -> isize {
    if per_window {
        if progman_changed {
            if let Some(hkl) = progman_hkl {
                return hkl;
            }
        }
        return tsf_desktop_hkl
            .or(progman_hkl)
            .or(active_hkl)
            .unwrap_or(fallback_hkl);
    }

    if progman_changed {
        if let Some(hkl) = progman_hkl {
            return hkl;
        }
    }
    active_hkl
        .or(tsf_desktop_hkl)
        .or(foreign_hkl)
        .or(progman_hkl)
        .unwrap_or(fallback_hkl)
}

/// Maps a TSF `TF_INPUTPROCESSORPROFILE` to a Win32 `HKL` for `ToUnicodeEx`.
pub(crate) fn hkl_from_tsf_profile(
    profile_type: u32,
    langid: u16,
    hkl: isize,
    hkl_substitute: isize,
    installed: &[isize],
) -> Option<isize> {
    if profile_type == TF_PROFILETYPE_KEYBOARDLAYOUT && hkl != 0 {
        return Some(hkl);
    }
    if profile_type == TF_PROFILETYPE_INPUTPROCESSOR {
        if hkl_substitute != 0 {
            return Some(hkl_substitute);
        }
        if hkl != 0 {
            return Some(hkl);
        }
        if langid != 0 {
            if let Some(&matched) = installed
                .iter()
                .find(|&&item| (item as usize & 0xFFFF) as u16 == langid)
            {
                return Some(matched);
            }
        }
    }
    None
}

fn read_per_window_setting() -> bool {
    let mut per_window = BOOL(0);
    // SAFETY: `SPI_GETTHREADLOCALINPUTSETTINGS` writes a single `BOOL`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETTHREADLOCALINPUTSETTINGS,
            0,
            Some((&mut per_window as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    ok && per_window.as_bool()
}

fn installed_hkls() -> Vec<isize> {
    // SAFETY: standard two-step `GetKeyboardLayoutList` query.
    unsafe {
        let count = GetKeyboardLayoutList(None);
        if count <= 0 {
            return Vec::new();
        }
        let mut list = vec![HKL::default(); count as usize];
        let filled = GetKeyboardLayoutList(Some(&mut list));
        if filled <= 0 {
            return Vec::new();
        }
        list.truncate(filled as usize);
        list.into_iter().map(|h| h.0 as isize).filter(|&h| h != 0).collect()
    }
}

fn query_tsf_hkl(lang_bar: &ITfLangBarMgr, tid: u32, installed: &[isize]) -> Option<isize> {
    let mut profiles: Option<ITfInputProcessorProfiles> = None;
    let mut resolved_tid = 0u32;
    // SAFETY: called only on the STA thread that created `lang_bar`.
    unsafe {
        lang_bar
            .GetInputProcessorProfiles(tid, &mut profiles, &mut resolved_tid)
            .ok()?;
    }
    let profiles = profiles?;
    let mgr: ITfInputProcessorProfileMgr = profiles.cast().ok()?;
    let mut prof = TF_INPUTPROCESSORPROFILE::default();
    // SAFETY: `prof` is stack-allocated and zero-initialized for `GetActiveProfile`.
    unsafe {
        mgr.GetActiveProfile(&GUID_TFCAT_TIP_KEYBOARD, &mut prof)
            .ok()?;
    }
    hkl_from_tsf_profile(
        prof.dwProfileType,
        prof.langid,
        prof.hkl.0 as isize,
        prof.hklSubstitute.0 as isize,
        installed,
    )
}

fn refresh_now(lang_bar: Option<&ITfLangBarMgr>, tid_hint: u32) {
    // Do not snapshot a pre-switch layout while the user is holding Win inside Win+Space.
    if crate::hotkeys::is_win_space_held() {
        return;
    }

    let per_window = read_per_window_setting();
    PER_WINDOW_LAYOUT.store(per_window, Ordering::Release);

    // SAFETY: `GetForegroundWindow` and `GetWindowThreadProcessId` inspect foreground state without blocking.
    let (fg_hwnd, fg_tid, fg_is_desktop, fg_is_shell) = unsafe {
        let fg = GetForegroundWindow();
        if HWND::is_invalid(&fg) {
            (HWND::default(), 0, false, false)
        } else {
            let mut pid = 0u32;
            let tid = GetWindowThreadProcessId(fg, Some(&mut pid));
            let is_shell = pid == std::process::id() || crate::hotkeys::is_host_pid(pid);
            let is_desktop = !is_shell && crate::input::is_desktop_class(fg);
            (fg, tid, is_desktop, is_shell)
        }
    };

    if fg_is_desktop && fg_tid != 0 {
        // SAFETY: kernel HKL query on the foreground desktop thread.
        let prog_hkl = unsafe { GetKeyboardLayout(fg_tid).0 as isize };
        if observe_progman_hkl(prog_hkl, per_window) {
            // A direct switch is stronger evidence than this pass's older TSF snapshot.
            return;
        }
    }

    let installed = installed_hkls();
    if let Some(lb) = lang_bar {
        if fg_is_desktop && fg_tid != 0 {
            if let Some(hkl) = query_tsf_hkl(lb, fg_tid, &installed) {
                DESKTOP_HKL.store(hkl, Ordering::Release);
            }
        }
        if !per_window {
            let tsf_hkl = if !fg_is_desktop && !fg_is_shell && fg_tid != 0 {
                query_tsf_hkl(lb, fg_tid, &installed)
                    .or_else(|| (tid_hint != 0 && tid_hint != fg_tid).then(|| query_tsf_hkl(lb, tid_hint, &installed)).flatten())
                    .or_else(|| query_tsf_hkl(lb, 0, &installed))
            } else {
                (tid_hint != 0)
                    .then(|| query_tsf_hkl(lb, tid_hint, &installed))
                    .flatten()
                    .or_else(|| query_tsf_hkl(lb, 0, &installed))
                    .or_else(|| (fg_tid != 0 && fg_tid != tid_hint).then(|| query_tsf_hkl(lb, fg_tid, &installed)).flatten())
            };
            if let Some(hkl) = tsf_hkl {
                publish_active_hkl(hkl, "tsf");
                return;
            }
        }
    }

    if !fg_is_desktop && !fg_is_shell && !HWND::is_invalid(&fg_hwnd) && fg_tid != 0 {
        // SAFETY: `fg_hwnd` was just validated as a non-desktop, non-shell window.
        let hkl = unsafe { GetKeyboardLayout(fg_tid).0 as isize };
        if hkl != 0 {
            FOREIGN_HKL.store(hkl, Ordering::Release);
            if !per_window {
                publish_active_hkl(hkl, "fg-fallback");
            }
        }
    }
}

#[implement(ITfLangBarEventSink)]
struct LangBarSink;

impl ITfLangBarEventSink_Impl for LangBarSink_Impl {
    fn OnSetFocus(&self, dwthreadid: u32) -> windows::core::Result<()> {
        request_refresh_for_thread(dwthreadid, false);
        Ok(())
    }

    fn OnThreadTerminate(&self, _dwthreadid: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnThreadItemChange(&self, dwthreadid: u32) -> windows::core::Result<()> {
        request_refresh_for_thread(dwthreadid, false);
        Ok(())
    }

    fn OnModalInput(
        &self,
        _dwthreadid: u32,
        _umsg: u32,
        _wparam: WPARAM,
        _lparam: LPARAM,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn ShowFloating(&self, _dwflags: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetItemFloatingRect(
        &self,
        _dwthreadid: u32,
        _rguid: *const GUID,
    ) -> windows::core::Result<RECT> {
        Err(windows::core::Error::from(E_NOTIMPL))
    }
}

#[implement(ITfLanguageProfileNotifySink)]
struct LanguageProfileSink;

impl ITfLanguageProfileNotifySink_Impl for LanguageProfileSink_Impl {
    fn OnLanguageChange(&self, _langid: u16) -> windows::core::Result<BOOL> {
        Ok(BOOL(1))
    }

    fn OnLanguageChanged(&self) -> windows::core::Result<()> {
        request_refresh(false);
        Ok(())
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND || HWND::is_invalid(&hwnd) {
        return;
    }
    // SAFETY: `GetWindowThreadProcessId` reads the foreground window's thread without blocking.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    request_refresh_for_thread(tid, false);
}

fn run_watcher() {
    // SAFETY: initializes STA COM for this thread only, registers local TSF/WinEvent observers,
    // pumps thread messages until `WM_QUIT`, and tears down every registered cookie/hook on exit.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    WORKER_TID.store(tid, Ordering::Release);

    let mut lang_bar: Option<ITfLangBarMgr> = None;
    let mut lang_bar_cookie = 0u32;
    let mut profiles: Option<ITfInputProcessorProfiles> = None;
    let mut source: Option<ITfSource> = None;
    let mut profile_cookie = 0u32;

    let ensure_tsf = |lang_bar: &mut Option<ITfLangBarMgr>,
                      lang_bar_cookie: &mut u32,
                      profiles: &mut Option<ITfInputProcessorProfiles>,
                      source: &mut Option<ITfSource>,
                      profile_cookie: &mut u32| {
        if !com_ok {
            return;
        }
        if lang_bar.is_none() {
            // SAFETY: called on our initialized STA thread; sink is an `#[implement]` COM object.
            unsafe {
                if let Ok(lb) = CoCreateInstance::<_, ITfLangBarMgr>(
                    &CLSID_TF_LangBarMgr,
                    None,
                    CLSCTX_INPROC_SERVER,
                ) {
                    let sink: ITfLangBarEventSink = LangBarSink.into();
                    if lb
                        .AdviseEventSink(&sink, HWND::default(), 0, lang_bar_cookie)
                        .is_err()
                    {
                        *lang_bar_cookie = 0;
                    }
                    *lang_bar = Some(lb);
                }
            }
        }
        if profiles.is_none() {
            // SAFETY: called on our initialized STA thread; sink is an `#[implement]` COM object.
            unsafe {
                if let Ok(p) = CoCreateInstance::<_, ITfInputProcessorProfiles>(
                    &CLSID_TF_InputProcessorProfiles,
                    None,
                    CLSCTX_INPROC_SERVER,
                ) {
                    if let Ok(src) = p.cast::<ITfSource>() {
                        let sink: ITfLanguageProfileNotifySink = LanguageProfileSink.into();
                        if let Ok(cookie) = src.AdviseSink(&ITfLanguageProfileNotifySink::IID, &sink)
                        {
                            *profile_cookie = cookie;
                        }
                        *source = Some(src);
                    }
                    *profiles = Some(p);
                }
            }
        }
    };

    ensure_tsf(
        &mut lang_bar,
        &mut lang_bar_cookie,
        &mut profiles,
        &mut source,
        &mut profile_cookie,
    );

    // SAFETY: `win_event_proc` is a valid out-of-context WinEvent callback pumped on this thread.
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            HMODULE::default(),
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    refresh_now(lang_bar.as_ref(), 0);
    crate::log_line(format!(
        "layout: watcher ready per_window={} tsf={} langbar_sink={} profile_sink={} winevent={} active_hkl=0x{:08X}",
        is_per_window_layout(),
        lang_bar.is_some(),
        lang_bar_cookie != 0,
        profile_cookie != 0,
        !fg_hook.is_invalid(),
        ACTIVE_HKL.load(Ordering::Acquire),
    ));

    let mut timer_fast: usize = 0;
    let mut timer_settle: usize = 0;
    let mut msg = MSG::default();
    // SAFETY: pumps Win32 messages and timers belonging strictly to this thread until `WM_QUIT`.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.0.is_null() && msg.message == WM_APP_REFRESH {
                REFRESH_QUEUED.store(false, Ordering::Release);
                ensure_tsf(
                    &mut lang_bar,
                    &mut lang_bar_cookie,
                    &mut profiles,
                    &mut source,
                    &mut profile_cookie,
                );
                let tid_hint = msg.lParam.0.max(0) as u32;
                refresh_now(lang_bar.as_ref(), tid_hint);
                if msg.wParam.0 != 0 {
                    timer_fast = SetTimer(None, timer_fast, RECHECK_FAST_MS, None);
                    timer_settle = SetTimer(None, timer_settle, RECHECK_SETTLE_MS, None);
                }
                continue;
            }
            if msg.hwnd.0.is_null()
                && msg.message == WM_TIMER
                && ((timer_fast != 0 && msg.wParam.0 == timer_fast)
                    || (timer_settle != 0 && msg.wParam.0 == timer_settle))
            {
                let id = msg.wParam.0;
                let _ = KillTimer(None, id);
                if id == timer_fast {
                    timer_fast = 0;
                } else if id == timer_settle {
                    timer_settle = 0;
                }
                refresh_now(lang_bar.as_ref(), 0);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if timer_fast != 0 {
            let _ = KillTimer(None, timer_fast);
        }
        if timer_settle != 0 {
            let _ = KillTimer(None, timer_settle);
        }
        if !fg_hook.is_invalid() {
            let _ = UnhookWinEvent(fg_hook);
        }
        if profile_cookie != 0 {
            if let Some(src) = &source {
                let _ = src.UnadviseSink(profile_cookie);
            }
        }
        if lang_bar_cookie != 0 {
            if let Some(lb) = &lang_bar {
                let _ = lb.UnadviseEventSink(lang_bar_cookie);
            }
        }
        drop(source);
        drop(profiles);
        drop(lang_bar);
        WORKER_TID.store(0, Ordering::Release);
        if com_ok {
            CoUninitialize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{hkl_from_tsf_profile, resolve_desktop_hkl};
    use windows::Win32::UI::TextServices::{
        TF_PROFILETYPE_INPUTPROCESSOR, TF_PROFILETYPE_KEYBOARDLAYOUT,
    };

    #[test]
    fn watcher_first_direct_desktop_change_survives_the_next_key() {
        use super::note_desktop_sample;
        use std::sync::atomic::{AtomicIsize, Ordering};
        const RU: isize = 0x0419_0419;
        const EN: isize = 0x0409_0409;
        let previous = AtomicIsize::new(0);
        let desktop = AtomicIsize::new(RU);
        assert!(!note_desktop_sample(&previous, &desktop, RU));
        assert!(note_desktop_sample(&previous, &desktop, EN)); // watcher sees it first
        assert!(!note_desktop_sample(&previous, &desktop, EN)); // next key has no delta
        assert_eq!(resolve_desktop_hkl(true, Some(EN), false,
            Some(desktop.load(Ordering::Acquire)), Some(RU), Some(RU), RU), EN);
    }

    #[test]
    fn desktop_resolution_prefers_tsf_when_progman_is_stale_and_honors_progman_changes() {
        // Real observed state: Progman is stale on EN (0x0409) while TSF/session is RU (0x0419).
        assert_eq!(
            resolve_desktop_hkl(
                false,
                Some(0x0409_0409),
                false,
                None,
                Some(0x0419_0419),
                Some(0x0419_0419),
                0x0409_0409,
            ),
            0x0419_0419
        );

        // When Progman directly receives a layout switch (e.g., Alt+Shift on desktop), it wins immediately.
        assert_eq!(
            resolve_desktop_hkl(
                false,
                Some(0x0419_0419),
                true,
                None,
                Some(0x0409_0409),
                Some(0x0409_0409),
                0x0409_0409,
            ),
            0x0419_0419
        );

        // In per-window layout mode, foreign window HKL never overrides the desktop's own layout.
        assert_eq!(
            resolve_desktop_hkl(
                true,
                Some(0x0409_0409),
                false,
                Some(0x0409_0409),
                Some(0x0419_0419),
                Some(0x0419_0419),
                0x0419_0419,
            ),
            0x0409_0409
        );
    }

    #[test]
    fn tsf_profile_maps_keyboard_layouts_and_ime_substitutes() {
        let installed = [0x0419_0419, 0x0409_0409];
        assert_eq!(
            hkl_from_tsf_profile(TF_PROFILETYPE_KEYBOARDLAYOUT, 0x0419, 0x0419_0419, 0, &installed),
            Some(0x0419_0419)
        );
        assert_eq!(
            hkl_from_tsf_profile(TF_PROFILETYPE_INPUTPROCESSOR, 0x0409, 0, 0x0409_0409, &installed),
            Some(0x0409_0409)
        );
        assert_eq!(
            hkl_from_tsf_profile(TF_PROFILETYPE_INPUTPROCESSOR, 0x0419, 0, 0, &installed),
            Some(0x0419_0419)
        );
        assert_eq!(
            hkl_from_tsf_profile(TF_PROFILETYPE_INPUTPROCESSOR, 0x0411, 0, 0, &installed),
            None
        );
    }
}
