use std::sync::{
    atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
    OnceLock, RwLock, mpsc::{sync_channel, SyncSender},
};
use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyboardLayout,
            GetKeyboardState, ToUnicodeEx, HKL, VK_CONTROL, VK_D, VK_ESCAPE, VK_LWIN,
            VK_MENU, VK_R, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            PostThreadMessageW, UnhookWindowsHookEx, WM_QUIT,
            CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW,
            GetWindowThreadProcessId, PostMessageW, SetWindowsHookExW,
            TranslateMessage, IsWindow, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_CHAR, WM_KEYDOWN,
            WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};
use tauri::AppHandle;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyDefinition {
    pub id: String,
    pub name: String,
    pub description: String,
    pub key: String,
    pub vk_code: u32,
    pub win_required: bool,
    pub ctrl_required: bool,
    pub alt_required: bool,
    pub shift_required: bool,
    pub swallow: bool,
    pub enabled: bool,
    pub scope: HotkeyScope,
    /// What a match publishes. `None` for the kernel's own entries, which publish
    /// `hotkey-pressed` with their id; a module's entry names its own event.
    pub event: Option<String>,
    /// Minimise every window and attach the desk before publishing.
    pub shows_desktop: bool,
}

/// Where a hotkey belongs. A `Desktop` hotkey fires only while the desktop or a
/// shell window is in front; anywhere else the key stays with Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotkeyScope {
    Desktop,
    Global,
}

impl HotkeyScope {
    fn admits(self, foreground: ForegroundClass) -> bool {
        match self {
            HotkeyScope::Global => true,
            HotkeyScope::Desktop => !matches!(foreground, ForegroundClass::Foreign),
        }
    }
}

static HOTKEYS: OnceLock<RwLock<Vec<HotkeyDefinition>>> = OnceLock::new();
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static INPUT_FOCUSED: AtomicBool = AtomicBool::new(false);
static INPUT_GENERATION: AtomicU32 = AtomicU32::new(0);
/// What the desk host last said about the keys, kept apart from the gate (`INPUT_FOCUSED`).
/// The kernel closes the gate on its own (a key or a press in another window), while the
/// host speaks only when its own state changes: with a menu or a surface open it keeps
/// wanting the keys, so after such a close it never spoke again and a field it showed
/// focused stayed dead. A press back on the host reopens the gate from this claim.
static HOST_WANTS_KEYS: AtomicBool = AtomicBool::new(false);
/// The host generation the claim came from: a successor does not inherit it.
static HOST_CLAIM_GENERATION: AtomicU64 = AtomicU64::new(0);
static HOST_PID: AtomicU32 = AtomicU32::new(0);
static HOST_FORWARDER: OnceLock<std::sync::Arc<ControlForwarder>> = OnceLock::new();

/// Bounded control queue for the native desktop host. Wheel messages share a single
/// coalesced slot so scroll streams never evict `InjectKey`, `FocusLost`, or `PointerOutside`.
struct ControlForwarder {
    queue: std::sync::Mutex<ForwarderQueue>,
    ready: std::sync::Condvar,
}

#[derive(Default)]
struct ForwarderQueue {
    control: std::collections::VecDeque<crate::host_supervisor::ControlMessage>,
    wheel: Option<crate::host_supervisor::ControlMessage>,
}

impl ControlForwarder {
    const CONTROL_CAPACITY: usize = 256;

    fn new() -> Self {
        Self {
            queue: std::sync::Mutex::new(ForwarderQueue::default()),
            ready: std::sync::Condvar::new(),
        }
    }

    fn push(&self, msg: crate::host_supervisor::ControlMessage) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        match msg {
            crate::host_supervisor::ControlMessage::Wheel { generation, x, y, delta, touchpad } => {
                match q.wheel.as_mut() {
                    Some(crate::host_supervisor::ControlMessage::Wheel {
                        generation: g,
                        x: px,
                        y: py,
                        delta: pd,
                        touchpad: tp,
                    }) if *g == generation && *tp == touchpad => {
                        *px = x;
                        *py = y;
                        *pd = pd.saturating_add(delta);
                    }
                    _ => {
                        q.wheel = Some(crate::host_supervisor::ControlMessage::Wheel {
                            generation,
                            x,
                            y,
                            delta,
                            touchpad,
                        });
                    }
                }
                self.ready.notify_one();
                true
            }
            other => {
                if q.control.len() >= Self::CONTROL_CAPACITY {
                    return false;
                }
                q.control.push_back(other);
                self.ready.notify_one();
                true
            }
        }
    }

    /// Priority-drains control events before the coalesced wheel slot.
    fn pop_blocking(&self) -> Option<crate::host_supervisor::ControlMessage> {
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(msg) = q.control.pop_front() {
                return Some(msg);
            }
            if let Some(msg) = q.wheel.take() {
                return Some(msg);
            }
            if crate::is_shutting_down() {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|p| p.into_inner());
        }
    }
}
// Escape release stays with the original target across foreground changes.
thread_local! {
    static ESC_TARGET: std::cell::Cell<Option<isize>> = const { std::cell::Cell::new(None) };
    static ESC_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ESC_NATIVE_GEN: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    // The layout the user last typed with in a foreign app. The desktop's foreground is
    // Explorer's, whose HKL is stale after a layout switch elsewhere; the hook thread is
    // the only writer and reader.
    static LAST_FOREIGN_HKL: std::cell::Cell<Option<isize>> = const { std::cell::Cell::new(None) };
}

pub fn set_host_pid(pid: u32) {
    HOST_PID.store(pid, Ordering::Release);
}

pub fn clear_host_pid(pid: u32) {
    let _ = HOST_PID.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
}

pub fn is_host_pid(pid: u32) -> bool {
    pid != 0 && HOST_PID.load(Ordering::Acquire) == pid
}

pub(crate) fn send_host_control(msg: crate::host_supervisor::ControlMessage) -> bool {
    #[cfg(test)]
    {
        let sent = TEST_HOST_SINK.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|tx| tx.try_send(msg.clone()).is_ok())
        });
        if let Some(ok) = sent {
            return ok;
        }
    }
    HOST_FORWARDER.get().is_some_and(|forwarder| forwarder.push(msg))
}

/// The kernel's own entries; a module adds its own through [`register_module_hotkeys`].
fn default_hotkeys() -> Vec<HotkeyDefinition> {
    vec![
        HotkeyDefinition {
            id: "win_d".to_string(),
            name: "Show Desktop".to_string(),
            description: "Toggle visibility of desktop widgets".to_string(),
            key: "Win+D".to_string(),
            vk_code: VK_D.0 as u32,
            win_required: true,
            ctrl_required: false,
            alt_required: false,
            shift_required: false,
            swallow: false,
            enabled: false,
            scope: HotkeyScope::Global,
            event: None,
            shows_desktop: false,
        },
        HotkeyDefinition {
            id: "win_r".to_string(),
            name: "Shell Run".to_string(),
            description: "Open shell launcher or terminal".to_string(),
            key: "Win+R".to_string(),
            vk_code: VK_R.0 as u32,
            win_required: true,
            ctrl_required: false,
            alt_required: false,
            shift_required: false,
            swallow: false,
            enabled: false,
            scope: HotkeyScope::Global,
            event: None,
            shows_desktop: false,
        },
    ]
}

/// Adds the modules' hotkeys (`Module::hotkeys`) to the table the hook reads. An id
/// already present is left as it is, so a second call changes nothing.
pub fn register_module_hotkeys<'a>(specs: impl IntoIterator<Item = &'a unidtk_api::HotkeySpec>) {
    let Ok(mut table) = get_registry().write() else {
        return;
    };
    for spec in specs {
        if table.iter().any(|entry| entry.id == spec.id) {
            continue;
        }
        table.push(HotkeyDefinition {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            key: spec.key.to_string(),
            vk_code: spec.vk_code,
            win_required: spec.win,
            ctrl_required: spec.ctrl,
            alt_required: spec.alt,
            shift_required: spec.shift,
            swallow: spec.swallow,
            enabled: true,
            scope: if spec.desktop_only { HotkeyScope::Desktop } else { HotkeyScope::Global },
            event: Some(spec.event.to_string()),
            shows_desktop: spec.shows_desktop,
        });
    }
}

fn get_registry() -> &'static RwLock<Vec<HotkeyDefinition>> {
    HOTKEYS.get_or_init(|| RwLock::new(default_hotkeys()))
}

pub fn list_hotkeys() -> Vec<HotkeyDefinition> {
    get_registry().read().map(|h| h.clone()).unwrap_or_default()
}

pub fn toggle_hotkey(id: &str, enabled: bool) -> Result<(), String> {
    let mut reg = get_registry().write().map_err(|e| e.to_string())?;
    if let Some(entry) = reg.iter_mut().find(|h| h.id == id) {
        entry.enabled = enabled;
        crate::log_line(format!("hotkeys: toggled '{id}' -> {enabled}"));
        Ok(())
    } else {
        Err(format!("Hotkey '{id}' not found in registry"))
    }
}

pub fn set_input_focus(_app: &AppHandle, focused: bool) -> Result<(), String> {
    set_web_input_focus(focused)
}

/// The WebView/DOM report: a delayed DOM focus message cannot claim input after the
/// user left us.
fn set_web_input_focus(focused: bool) -> Result<(), String> {
    let focused = focused && !matches!(foreground_class(), ForegroundClass::Foreign);
    apply_input_focus(focused, "page");
    Ok(())
}

/// The native host's report, stored raw: clicking a WorkerW child does not restore the
/// Desktop foreground, so a Foreign filter here would latch input off forever. The hook
/// already gates every key on the live foreground, which makes the filter redundant.
pub fn set_native_input_focus(focused: bool) -> Result<(), String> {
    HOST_CLAIM_GENERATION.store(crate::host_supervisor::active_generation().unwrap_or(0), Ordering::SeqCst);
    HOST_WANTS_KEYS.store(focused, Ordering::SeqCst);
    apply_input_focus(focused, "desk host");
    Ok(())
}

/// A real press on the desk host (`NativePointerAction::KeepFocusHostOwnsClick`).
pub fn host_pressed() {
    // Describe the next keys after every press on the host too, not only after a focus
    // report: a field that shows its caret and does not type leaves its trace this way.
    KEYS_TO_DESCRIBE.store(3, Ordering::Relaxed);
    let current = crate::host_supervisor::active_generation();
    if reopen_gate_for_host(&INPUT_FOCUSED, &HOST_WANTS_KEYS, &HOST_CLAIM_GENERATION, current) {
        let input_generation = INPUT_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        crate::log_line(format!(
            "input-focus: a press on the desk host gives it the keys back (it still wants them), foreground={}, input generation {input_generation}",
            foreground_class().name()
        ));
    }
}

/// Opens a closed gate when the host still claims the keys for the generation that runs.
fn reopen_gate_for_host(gate: &AtomicBool, wants: &AtomicBool, claim: &AtomicU64, current: Option<u64>) -> bool {
    if !wants.load(Ordering::SeqCst) || current != Some(claim.load(Ordering::SeqCst)) {
        return false;
    }
    gate.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}

/// Key-downs still to describe in the log after a field took the keyboard: where each one
/// went and why. A field that did not type ("ни символы, ни Ctrl+V") left no trace of
/// whether the keys reached the host, went to another window or were dropped.
static KEYS_TO_DESCRIBE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Logs where a key-down went while [`KEYS_TO_DESCRIBE`] lasts.
fn describe_key(vk: u32, route: &str) {
    let left = KEYS_TO_DESCRIBE.load(Ordering::Relaxed);
    if left == 0 || matches!(vk, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5) {
        return;
    }
    KEYS_TO_DESCRIBE.store(left - 1, Ordering::Relaxed);
    crate::log_line(format!("input-focus: key vk=0x{vk:02X} {route}"));
}

fn apply_input_focus(focused: bool, reporter: &str) {
    let was_focused = INPUT_FOCUSED.swap(focused, Ordering::SeqCst);
    let input_generation = INPUT_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if focused != was_focused || focused {
        crate::log_line(format!(
            "input-focus: {reporter} reports focused={focused} (was {was_focused}), input generation {input_generation}"
        ));
    }
    if focused {
        KEYS_TO_DESCRIBE.store(3, Ordering::Relaxed);
    }
    if was_focused && !focused && crate::is_native_host() {
        if let Some(generation) = crate::host_supervisor::active_generation() {
            let _ = send_host_control(crate::host_supervisor::ControlMessage::FocusLost {
                generation,
                input_generation: input_generation as u64,
            });
        }
    }
}

/// The kernel takes the keyboard back from the desk; `reason` is logged when a field had it.
pub fn reset_input_focus(reason: &str) {
    let was_focused = INPUT_FOCUSED.swap(false, Ordering::SeqCst);
    let input_generation = INPUT_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if was_focused {
        crate::log_line(format!("input-focus: reset ({reason}), input generation {input_generation}"));
    }
    if was_focused && crate::is_native_host() {
        if let Some(generation) = crate::host_supervisor::active_generation() {
            let _ = send_host_control(crate::host_supervisor::ControlMessage::FocusLost {
                generation,
                input_generation: input_generation as u64,
            });
        }
    }
}

/// Class of the foreground window at the moment Escape is pressed.
#[derive(Clone, Copy)]
enum ForegroundClass {
    /// Our own window: the key reaches the DOM natively; a copy would double the event.
    Shell,
    /// Desktop: our wallpaper window is a child of WorkerW, so it does not
    /// receive the foreground; only the hook delivers keyboard input. This is the normal shell context.
    Desktop,
    /// Another application: the user has left the shell.
    Foreign,
}

impl ForegroundClass {
    fn name(self) -> &'static str {
        match self {
            ForegroundClass::Shell => "shell",
            ForegroundClass::Desktop => "desktop",
            ForegroundClass::Foreign => "foreign",
        }
    }
}

fn classify_foreground_pid(pid: u32, desktop_class: bool) -> ForegroundClass {
    if pid == std::process::id() || is_host_pid(pid) {
        ForegroundClass::Shell
    } else if desktop_class {
        ForegroundClass::Desktop
    } else {
        ForegroundClass::Foreign
    }
}

fn foreground_class() -> ForegroundClass {
    #[cfg(test)]
    if let Some(class) = TEST_FOREGROUND.with(|value| value.get()) { return class; }
    unsafe {
        let fg = GetForegroundWindow();
        if HWND::is_invalid(&fg) {
            // Unknown foreground must never grant global text interception.
            return ForegroundClass::Foreign;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid as *mut u32));
        classify_foreground_pid(pid, crate::input::is_desktop_class(fg))
    }
}

/// Copy Escape only from desktop; foreign applications keep native input.
/// The release uses the original validated target, never a newly focused HWND.
fn forward_escape_to_shell(vk: u32, msg: u32, scan_code: isize) {
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    // The page's failsafe: Esc always releases the text-input capture, otherwise after the
    // field closes the hook would keep swallowing typing into a foreign window. The native
    // host instead receives the Escape with its focus intact and decides what it does (one
    // press blurs a field, the next closes the top surface, `r[motion.lifo-stack]`); it reports
    // the focus it is left with, and a foreign foreground already resets it in the hook.
    if !crate::is_native_host() {
        reset_input_focus("Escape on the page");
    }

    if crate::is_native_host() {
        if is_down {
            if ESC_DOWN.with(|slot| slot.replace(true)) {
                return;
            }
            if matches!(foreground_class(), ForegroundClass::Desktop) {
                if let Some(generation) = crate::host_supervisor::active_generation() {
                    ESC_NATIVE_GEN.with(|slot| slot.set(Some(generation)));
                    let _ = send_host_control(crate::host_supervisor::ControlMessage::InjectKey {
                        generation,
                        input_generation: INPUT_GENERATION.load(Ordering::SeqCst) as u64,
                        vk,
                        scan_code: scan_code as u32,
                        extended: false,
                        pressed: true,
                        repeat: false,
                        shift: false,
                        ctrl: false,
                        alt: false,
                        win: false,
                        text: None,
                        key_base: None,
                    });
                }
            } else {
                ESC_NATIVE_GEN.with(|slot| slot.set(None));
            }
        } else {
            ESC_DOWN.with(|slot| slot.set(false));
            if let Some(generation) = ESC_NATIVE_GEN.with(|slot| slot.take()) {
                // ESC_NATIVE_GEN is thread-local, so a lifecycle reset on another thread
                // cannot clear it; drop a stored generation the host's restart has stale'd.
                // Focus loss alone does not drop it: the release must complete the down
                // even after a blur, and the blur's input_generation stamps out stray keys.
                if crate::host_supervisor::active_generation() == Some(generation) {
                    let _ = send_host_control(crate::host_supervisor::ControlMessage::InjectKey {
                        generation,
                        input_generation: INPUT_GENERATION.load(Ordering::SeqCst) as u64,
                        vk,
                        scan_code: scan_code as u32,
                        extended: false,
                        pressed: false,
                        repeat: false,
                        shift: false,
                        ctrl: false,
                        alt: false,
                        win: false,
                        text: None,
                        key_base: None,
                    });
                }
            }
        }
        return;
    }

    let target = if is_down {
        if ESC_DOWN.with(|slot| slot.replace(true)) {
            return;
        }
        let target = if matches!(foreground_class(), ForegroundClass::Desktop) {
            crate::input::get_last_key_target().map(|target| target.0 as isize)
        } else { None };
        ESC_TARGET.with(|slot| slot.set(target));
        target
    } else {
        ESC_DOWN.with(|slot| slot.set(false));
        ESC_TARGET.with(|slot| slot.take())
    };
    if let Some(target) = target {
        let target = HWND(target as _);
        if crate::input::is_key_target(target) {
            let _ = unsafe { PostMessageW(target, msg, WPARAM(vk as usize),
                key_lparam(scan_code as u32, false, !is_down)) };
        }
    }
}

// Ownership is local to the hook thread; system modifier pairs are never owned.
#[derive(Clone, Copy)]
struct KeyOwner { target: isize, native_host: bool, key_messages: bool, scan: u32, extended: bool, generation: u32 }
thread_local! {
    static KEY_OWNERS: std::cell::RefCell<[Option<KeyOwner>; 256]> = const {
        std::cell::RefCell::new([None; 256])
    };
}
static ACTIONS: OnceLock<SyncSender<String>> = OnceLock::new();
/// The foreground window when the hook last queued a hotkey, so the action thread can say
/// over what it fired. The hook only stores it: naming it is too slow for the hook.
static TRIGGER_FOREGROUND: AtomicIsize = AtomicIsize::new(0);

/// `class pid=N` of a window, for the log.
fn describe_window(hwnd: isize) -> String {
    let hwnd = HWND(hwnd as _);
    let mut class = [0u16; 128];
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut class) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32)) };
    format!("0x{:X} {} pid={pid}", hwnd.0 as usize, String::from_utf16_lossy(&class[..len.max(0) as usize]))
}

fn system_key(vk: u32) -> bool {
    matches!(vk, 0x10..=0x14 | 0x5B..=0x5C | 0x90..=0x91 | 0xA0..=0xA5)
}
fn key_lparam(scan: u32, extended: bool, up: bool) -> LPARAM {
    LPARAM((1usize | ((scan as usize & 0xff) << 16)
        | ((extended as usize) << 24) | if up { 3usize << 30 } else { 0 }) as isize)
}
fn remember_key(vk: u32, owner: KeyOwner) {
    KEY_OWNERS.with(|keys| keys.borrow_mut()[vk as usize] = Some(owner));
}

#[derive(Clone, Copy, Default)]
struct Modifiers { win: bool, ctrl: bool, lalt: bool, ralt: bool, shift: bool }

impl Modifiers {
    /// Any Alt held: what `InjectKey` reports to the host, AltGr included.
    fn alt(self) -> bool { self.lalt || self.ralt }
    /// AltGr: right Alt alone, a text modifier on many layouts (€, @, ą), not a menu chord.
    fn altgr(self) -> bool { self.ralt && !self.lalt && !self.ctrl }
}

fn modifiers() -> Modifiers {
    #[cfg(test)]
    if let Some(held) = TEST_MODIFIERS.with(|value| value.get()) { return held; }
    let pressed = |key: i32| unsafe { (GetAsyncKeyState(key) as u16 & 0x8000) != 0 };
    Modifiers {
        win: pressed(VK_LWIN.0 as i32) || pressed(VK_RWIN.0 as i32),
        ctrl: pressed(VK_CONTROL.0 as i32),
        lalt: pressed(0xA4),
        ralt: pressed(0xA5),
        shift: pressed(VK_SHIFT.0 as i32),
    }
}

/// A Win chord that we consume must not open the Start menu on the Win release:
/// an unassigned key between the Win down and up cancels it.
fn mask_start_menu() {
    #[cfg(test)]
    { START_MASKS.with(|count| count.set(count.get() + 1)); }
    #[cfg(not(test))]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP};
        keybd_event(0xE8, 0, Default::default(), 0);
        keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
    }
}

fn vk_is_chord(ctrl: bool, vk: u32) -> bool {
    ctrl && matches!(vk, 0x41 | 0x43 | 0x56 | 0x58 | 0x59 | 0x5A)
}

fn vk_is_navigation(vk: u32) -> bool {
    matches!(vk, 0x08 | 0x09 | 0x0D | 0x1B | 0x2E | 0x23..=0x28)
}

/// Whether ordinary text translation runs: AltGr types, left Alt is a menu chord.
fn text_translation_allowed(mods: Modifiers, vk: u32) -> bool {
    !mods.ctrl && !mods.lalt && !mods.win && !vk_is_chord(mods.ctrl, vk) && !vk_is_navigation(vk)
}

/// The layout to translate with. Over the desktop the foreground is Explorer's, whose
/// HKL is stale after the user switched layout in a foreign app; the last foreign HKL
/// the hook saw is the layout the user actually types with.
fn translation_hkl() -> HKL {
    unsafe {
        let fg = GetForegroundWindow();
        let thread_id = if HWND::is_invalid(&fg) { 0 } else { GetWindowThreadProcessId(fg, None) };
        let foreground = GetKeyboardLayout(thread_id);
        if matches!(foreground_class(), ForegroundClass::Desktop) {
            if let Some(cached) = LAST_FOREIGN_HKL.with(|slot| slot.get()) {
                return HKL(cached as *mut _);
            }
        }
        foreground
    }
}

/// CapsLock's toggle bit from the async state: the hook thread's queue never processes
/// key messages, so `GetKeyState` would read a stale toggle.
fn caps_lock_on() -> bool {
    unsafe { (GetAsyncKeyState(0x14) as u16 & 1) != 0 }
}

unsafe fn translate_key_strings(
    vk: u32,
    scan_code: u32,
    mods: Modifiers,
) -> (Option<String>, Option<char>) {
    let hkl = translation_hkl();

    // Flag 0x04 leaves the dead-key state untouched: accents never compose. Documented
    // limitation (the Latin+Cyrillic decision); full dead-key state management is out of scope.
    let base_state = [0u8; 256];
    let mut base_chars = [0u16; 8];
    let base_count = ToUnicodeEx(vk, scan_code, &base_state, &mut base_chars, 0x04, hkl);
    let key_base = if base_count > 0 {
        String::from_utf16_lossy(&base_chars[..(base_count as usize).min(base_chars.len())])
            .chars()
            .find(|c| !c.is_control())
    } else {
        None
    };

    let text = if text_translation_allowed(mods, vk) {
        let mut key_state = [0u8; 256];
        let _ = GetKeyboardState(&mut key_state);
        key_state[VK_SHIFT.0 as usize] = if mods.shift { 0x80 } else { 0 };
        // AltGr is Ctrl+Alt inside the layout tables: both states select its column.
        key_state[VK_CONTROL.0 as usize] = if mods.altgr() { 0x80 } else { 0 };
        key_state[VK_MENU.0 as usize] = if mods.altgr() { 0x80 } else { 0 };
        key_state[0x14] = u8::from(caps_lock_on());
        let mut chars = [0u16; 8];
        let count = ToUnicodeEx(vk, scan_code, &key_state, &mut chars, 0x04, hkl);
        if count > 0 {
            let s = String::from_utf16_lossy(&chars[..(count as usize).min(chars.len())]);
            if !s.is_empty() && !s.chars().all(|c| c.is_control()) {
                Some(s)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    (text, key_base)
}

fn forward_host_key(
    vk: u32,
    scan_code: u32,
    extended: bool,
    pressed: bool,
    repeat: bool,
    mods: Modifiers,
    text: Option<String>,
    key_base: Option<char>,
    generation: u64,
) -> bool {
    let sent = send_host_control(crate::host_supervisor::ControlMessage::InjectKey {
        generation,
        // Stamped at send time: a key queued before a blur carries an older input
        // generation than the FocusLost the host receives first, and the host drops it.
        input_generation: INPUT_GENERATION.load(Ordering::SeqCst) as u64,
        vk,
        scan_code,
        extended,
        pressed,
        repeat,
        shift: mods.shift,
        ctrl: mods.ctrl,
        alt: mods.alt(),
        win: mods.win,
        text,
        key_base,
    });
    sent
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 { return CallNextHookEx(None, code, wparam, lparam); }
    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    // Our Start-mask injection and other synthetic input must not enter routing.
    if kb.flags.0 & LLKHF_INJECTED.0 != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let msg = wparam.0 as u32;
    let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
    let up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
    let vk = kb.vkCode;
    if vk >= 256 || (!down && !up) {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let foreground = foreground_class();
    if matches!(foreground, ForegroundClass::Foreign) {
        // Remember the layout the user actually types with; Explorer's own HKL goes
        // stale after a layout switch in a foreign app (see translation_hkl).
        let fg = GetForegroundWindow();
        if !HWND::is_invalid(&fg) {
            let hkl = GetKeyboardLayout(GetWindowThreadProcessId(fg, None));
            LAST_FOREIGN_HKL.with(|slot| slot.set(Some(hkl.0 as isize)));
        }
        if down {
            describe_key(vk, "went to a foreign window");
        }
        reset_input_focus("a key while a foreign window is in front");
    }

    // A release belongs to the original successful down, even after Alt+Tab.
    let owner = KEY_OWNERS.with(|keys| {
        let mut keys = keys.borrow_mut();
        if up { keys[vk as usize].take() } else { keys[vk as usize] }
    });
    if let Some(owner) = owner {
        if up {
            if owner.native_host {
                if let Some(gen_id) = crate::host_supervisor::active_generation() {
                    let mods = modifiers();
                    let _ = forward_host_key(
                        vk,
                        owner.scan,
                        owner.extended,
                        false,
                        false,
                        mods,
                        None,
                        None,
                        gen_id,
                    );
                }
                return LRESULT(1);
            }
            if owner.target != 0 && owner.key_messages && crate::input::is_key_target(HWND(owner.target as _)) {
                let _ = PostMessageW(HWND(owner.target as _), WM_KEYUP, WPARAM(vk as usize),
                    key_lparam(owner.scan, owner.extended, true));
            }
            return LRESULT(1);
        }
        // Never leak repeats of a swallowed down into a newly active application.
        if owner.native_host {
            if matches!(foreground, ForegroundClass::Desktop)
                && owner.generation == INPUT_GENERATION.load(Ordering::SeqCst)
                && INPUT_FOCUSED.load(Ordering::SeqCst)
            {
                // Same gate as the down path: after a host restart the repeats must not
                // vanish silently while the focus flag stays on.
                match crate::host_supervisor::active_generation() {
                    Some(gen_id) => {
                        let mods = modifiers();
                        let (text, key_base) = translate_key_strings(vk, owner.scan, mods);
                        let _ = forward_host_key(
                            vk,
                            owner.scan,
                            owner.extended,
                            true,
                            true,
                            mods,
                            text,
                            key_base,
                            gen_id,
                        );
                    }
                    None => reset_input_focus("a key repeat with no desk host"),
                }
            }
            return LRESULT(1);
        }
        if matches!(foreground, ForegroundClass::Desktop) && owner.target != 0
            && owner.generation == INPUT_GENERATION.load(Ordering::SeqCst)
            && INPUT_FOCUSED.load(Ordering::SeqCst) && crate::input::is_key_target(HWND(owner.target as _)) {
            if owner.key_messages {
                let repeat = key_lparam(owner.scan, owner.extended, false).0 | (1isize << 30);
                let _ = PostMessageW(HWND(owner.target as _), WM_KEYDOWN, WPARAM(vk as usize), LPARAM(repeat));
            } else {
                // Continue text translation only into the original target below.
            }
            if owner.key_messages { return LRESULT(1); }
        } else {
            return LRESULT(1);
        }
    } else if up {
        // This includes every modifier/toggle release: its down went to Windows.
        if vk == VK_ESCAPE.0 as u32 { forward_escape_to_shell(vk, msg, kb.scanCode as isize); }
        return CallNextHookEx(None, code, wparam, lparam);
    }

    if vk == VK_ESCAPE.0 as u32 {
        forward_escape_to_shell(vk, msg, kb.scanCode as isize);
        return CallNextHookEx(None, code, wparam, lparam);
    }
    if system_key(vk) { return CallNextHookEx(None, code, wparam, lparam); }
    let mods = modifiers();

    // Global shortcuts run before text routing; callbacks execute off the hook.
    // A hotkey's Alt is the menu Alt (left); AltGr types text instead.
    let hotkey = get_registry().try_read().ok().and_then(|keys| keys.iter().find(|key|
        key.enabled && key.vk_code == vk && key.win_required == mods.win
        && key.ctrl_required == mods.ctrl && key.alt_required == mods.lalt
        && key.shift_required == mods.shift && key.scope.admits(foreground)).cloned());
    if let Some(key) = hotkey {
        TRIGGER_FOREGROUND.store(GetForegroundWindow().0 as isize, Ordering::Relaxed);
        if ACTIONS.get().is_some_and(|tx| tx.try_send(key.id.clone()).is_ok()) {
            if key.swallow {
                if key.win_required { mask_start_menu(); }
                remember_key(vk, KeyOwner { target: 0, native_host: false, key_messages: false,
                    scan: kb.scanCode, extended: kb.flags.0 & 1 != 0,
                    generation: INPUT_GENERATION.load(Ordering::SeqCst) });
                return LRESULT(1);
            }
        }
        return CallNextHookEx(None, code, wparam, lparam);
    }
    // Foreign windows always receive native input; our own foreground does too.
    // Only LEFT Alt blocks text routing (menu shortcuts); AltGr is a text modifier.
    if !matches!(foreground, ForegroundClass::Desktop)
        || !INPUT_FOCUSED.load(Ordering::SeqCst) || mods.win || mods.lalt
    {
        describe_key(vk, &format!(
            "left to Windows: foreground={} focused={} win={} left-alt={}",
            foreground.name(), INPUT_FOCUSED.load(Ordering::SeqCst), mods.win, mods.lalt
        ));
        return if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) };
    }

    if crate::is_native_host() {
        let Some(gen_id) = crate::host_supervisor::active_generation() else {
            describe_key(vk, "has no desk host to go to");
            reset_input_focus("a key with no desk host");
            return if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) };
        };
        let chord = vk_is_chord(mods.ctrl, vk);
        let navigation = vk_is_navigation(vk);
        if mods.ctrl && !chord && !navigation {
            return if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) };
        }
        let (text, key_base) = translate_key_strings(vk, kb.scanCode, mods);
        let extended = kb.flags.0 & 1 != 0;
        let repeat = owner.is_some();
        describe_key(vk, &format!(
            "forwarded to the desk host: ctrl={} text={}",
            mods.ctrl,
            if text.is_some() { "yes" } else { "none" }
        ));
        if forward_host_key(vk, kb.scanCode, extended, true, repeat, mods, text, key_base, gen_id) {
            remember_key(vk, KeyOwner {
                target: 0,
                native_host: true,
                key_messages: chord || navigation,
                scan: kb.scanCode,
                extended,
                generation: INPUT_GENERATION.load(Ordering::SeqCst),
            });
            return LRESULT(1);
        }
        return if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) };
    }

    let target = owner.filter(|owned| owned.target != 0).map(|owned| HWND(owned.target as _))
        .or_else(crate::input::get_last_key_target);
    let Some(target) = target else {
        reset_input_focus("a key with no page target");
        return CallNextHookEx(None, code, wparam, lparam);
    };
    if !IsWindow(target).as_bool() || !crate::input::is_key_target(target) {
        reset_input_focus("the page's key target is gone");
        return CallNextHookEx(None, code, wparam, lparam);
    }
    // Unknown Ctrl chords remain with Windows. Supported editing chords are
    // delivered as key messages, while ordinary text is translated only once.
    let chord = mods.ctrl && matches!(vk, 0x41 | 0x43 | 0x56 | 0x58 | 0x5A);
    if mods.ctrl && !chord { return if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) }; }
    let navigation = matches!(vk, 0x08 | 0x09 | 0x0D | 0x2E | 0x25..=0x28 | 0x24 | 0x23);
    let key_messages = chord || navigation;
    let delivered = if key_messages {
        PostMessageW(target, WM_KEYDOWN, WPARAM(vk as usize),
            key_lparam(kb.scanCode, kb.flags.0 & 1 != 0, false)).is_ok()
    } else {
        let mut key_state = [0u8; 256];
        let _ = GetKeyboardState(&mut key_state);
        key_state[VK_SHIFT.0 as usize] = if mods.shift { 0x80 } else { 0 };
        // AltGr is Ctrl+Alt inside the layout tables: both states select its column.
        key_state[VK_CONTROL.0 as usize] = if mods.altgr() { 0x80 } else { 0 };
        key_state[VK_MENU.0 as usize] = if mods.altgr() { 0x80 } else { 0 };
        key_state[0x14] = u8::from(caps_lock_on());
        let hkl = translation_hkl();
        let mut chars = [0u16; 8];
        let count = ToUnicodeEx(vk, kb.scanCode, &key_state, &mut chars, 0x04, hkl);
        count > 0 && chars[..(count as usize).min(chars.len())].iter().all(|ch|
            PostMessageW(target, WM_CHAR, WPARAM(*ch as usize), LPARAM(1)).is_ok())
    };
    if delivered {
        remember_key(vk, KeyOwner { target: target.0 as isize, native_host: false, key_messages,
            scan: kb.scanCode, extended: kb.flags.0 & 1 != 0,
            generation: INPUT_GENERATION.load(Ordering::SeqCst) });
        return LRESULT(1);
    }
    if owner.is_some() { LRESULT(1) } else { CallNextHookEx(None, code, wparam, lparam) }
}

pub fn init(app: AppHandle) {
    let _ = APP_HANDLE.set(app);
    let forwarder = std::sync::Arc::new(ControlForwarder::new());
    let _ = HOST_FORWARDER.set(forwarder.clone());
    std::thread::Builder::new().name("host-key-forwarder".into()).spawn(move || {
        while let Some(msg) = forwarder.pop_blocking() {
            if crate::is_shutting_down() { break; }
            let _ = crate::host_supervisor::send_control(&msg);
        }
    }).expect("spawn host key forwarder");
    let (tx, rx) = sync_channel::<String>(32);
    let _ = ACTIONS.set(tx);
    std::thread::Builder::new().name("hotkey-actions".into()).spawn(move || {
        while let Ok(id) = rx.recv() {
            if crate::is_shutting_down() { break; }
            if let Some(app) = APP_HANDLE.get() {
                let action = get_registry().read().ok().and_then(|table| {
                    table.iter().find(|entry| entry.id == id).map(|entry| (entry.event.clone(), entry.shows_desktop))
                });
                match action {
                    Some((Some(event), shows_desktop)) => {
                        let over = describe_window(TRIGGER_FOREGROUND.load(Ordering::Relaxed));
                        crate::log_line(format!("hotkeys: {id} triggered over {over} (ours: pid={}), publishing {event}", std::process::id()));
                        if shows_desktop {
                            crate::wallpaper::minimize_all_windows();
                            crate::request_wallpaper_visible(app);
                        }
                        unidtk_api::emit(&event, serde_json::json!(""));
                    }
                    _ => unidtk_api::emit("hotkey-pressed", serde_json::json!(id)),
                }
            }
        }
    }).expect("spawn hotkey dispatcher");

    std::thread::spawn(|| {
        unsafe {
            let h_instance = match GetModuleHandleW(None) {
                Ok(h) => HINSTANCE(h.0),
                Err(_) => HINSTANCE::default(),
            };

            let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), h_instance, 0) {
                Ok(hook) => {
                    crate::log_line("hotkeys: WH_KEYBOARD_LL dispatcher installed");
                    hook
                }
                Err(err) => {
                    crate::log_line(format!("hotkeys: WH_KEYBOARD_LL hook failed: {err}"));
                    return;
                }
            };
            HOOK_THREAD.store(windows::Win32::System::Threading::GetCurrentThreadId(), Ordering::SeqCst);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).into() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // The hook belongs to this thread, so it is released here.
            let _ = UnhookWindowsHookEx(hook);
        }
    });
}

/// Thread that owns the keyboard hook; 0 until it is installed.
static HOOK_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Ask the hook thread to leave its message loop and unhook. Does not wait.
pub fn shutdown() {
    let thread = HOOK_THREAD.swap(0, Ordering::SeqCst);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
struct TestHostSinkGuard;

#[cfg(test)]
impl Drop for TestHostSinkGuard {
    fn drop(&mut self) {
        TEST_HOST_SINK.with(|slot| *slot.borrow_mut() = None);
    }
}

#[cfg(test)]
fn install_test_host_sink(
    tx: SyncSender<crate::host_supervisor::ControlMessage>,
) -> TestHostSinkGuard {
    TEST_HOST_SINK.with(|slot| *slot.borrow_mut() = Some(tx));
    TestHostSinkGuard
}

#[cfg(test)]
fn translate_and_forward_test_key(
    vk: u32,
    scan_code: u32,
    extended: bool,
    pressed: bool,
    repeat: bool,
    mods: Modifiers,
    text: Option<String>,
    key_base: Option<char>,
    generation: u64,
) -> bool {
    forward_host_key(
        vk, scan_code, extended, pressed, repeat, mods, text, key_base, generation,
    )
}

#[cfg(test)]
thread_local! {
    static TEST_FOREGROUND: std::cell::Cell<Option<ForegroundClass>> = const { std::cell::Cell::new(None) };
    static TEST_MODIFIERS: std::cell::Cell<Option<Modifiers>> = const { std::cell::Cell::new(None) };
    static START_MASKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static TEST_HOST_SINK: std::cell::RefCell<Option<SyncSender<crate::host_supervisor::ControlMessage>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod host_claim_tests {
    use super::reopen_gate_for_host;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    // Live, 2026-11-26: with the menu open the subscription field showed its caret, the
    // kernel had closed the gate when the user went to another window, and the host,
    // which still wanted the keys, never said so again: no letter typed.
    #[test]
    fn a_press_on_the_host_reopens_the_gate_it_still_claims() {
        let (gate, wants, claim) = (AtomicBool::new(false), AtomicBool::new(true), AtomicU64::new(3));
        assert!(reopen_gate_for_host(&gate, &wants, &claim, Some(3)));
        assert!(gate.load(Ordering::SeqCst));
        assert!(!reopen_gate_for_host(&gate, &wants, &claim, Some(3)), "an open gate is not reopened");
    }

    #[test]
    fn a_host_that_gave_the_keys_up_or_its_successor_does_not_reopen_the_gate() {
        let gate = AtomicBool::new(false);
        assert!(!reopen_gate_for_host(&gate, &AtomicBool::new(false), &AtomicU64::new(3), Some(3)));
        assert!(!reopen_gate_for_host(&gate, &AtomicBool::new(true), &AtomicU64::new(3), Some(4)));
        assert!(!reopen_gate_for_host(&gate, &AtomicBool::new(true), &AtomicU64::new(3), None));
        assert!(!gate.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod input_safety_tests {
    use super::*;
    // Exercise the real callback with stale DOM focus and native (non-injected)
    // records. No physical keys are synthesized and no hook is installed.
    #[test]
    fn foreign_input_and_system_pairs_are_never_stolen() {
        TEST_FOREGROUND.with(|slot| slot.set(Some(ForegroundClass::Foreign)));
        let callback = |vk, msg| unsafe {
            let record = KBDLLHOOKSTRUCT { vkCode: vk, scanCode: 28, ..Default::default() };
            keyboard_hook_proc(0, WPARAM(msg as usize), LPARAM(&record as *const _ as isize)).0
        };
        for vk in [0x0D, 0x41, 0x08, 0x14, 0x10, 0x11, 0x12, 0x5B, 0xA0, 0x90] {
            INPUT_FOCUSED.store(true, Ordering::SeqCst);
            assert_ne!(callback(vk, WM_KEYDOWN), 1, "stole foreign down {vk}");
            assert!(!INPUT_FOCUSED.load(Ordering::SeqCst));
            assert_ne!(callback(vk, WM_KEYUP), 1, "stole foreign up {vk}");
        }
        TEST_FOREGROUND.with(|slot| slot.set(Some(ForegroundClass::Desktop)));
        for vk in [0x14, 0x10, 0x11, 0x12, 0x5B, 0xA0, 0x90] {
            INPUT_FOCUSED.store(true, Ordering::SeqCst);
            assert_ne!(callback(vk, WM_KEYDOWN), 1);
            assert_ne!(callback(vk, WM_KEYUP), 1);
        }
        TEST_FOREGROUND.with(|slot| slot.set(Some(ForegroundClass::Foreign)));
        remember_key(0x45, KeyOwner { target: 0, native_host: false, key_messages: false, scan: 18,
            extended: false, generation: INPUT_GENERATION.load(Ordering::SeqCst) });
        assert_eq!(callback(0x45, WM_KEYDOWN), 1, "leaked owned repeat after switch");
        assert_eq!(callback(0x45, WM_KEYUP), 1, "lost owned release after switch");
        assert_ne!(callback(0x45, WM_KEYUP), 1, "stole unowned release");
        KEY_OWNERS.with(|keys| *keys.borrow_mut() = [None; 256]);
        reset_input_focus("test");
        TEST_FOREGROUND.with(|slot| slot.set(None));
    }

    // A desktop-scoped hotkey still leaves a foreign application's keys to Windows.
    #[test]
    fn a_desktop_scope_admits_the_desktop_and_the_shell_only() {
        assert!(HotkeyScope::Desktop.admits(ForegroundClass::Desktop));
        assert!(HotkeyScope::Desktop.admits(ForegroundClass::Shell));
        assert!(!HotkeyScope::Desktop.admits(ForegroundClass::Foreign));
        assert!(HotkeyScope::Global.admits(ForegroundClass::Foreign));
    }

    // Win+E opens the shell's Explorer whatever is in front (the owner's decision,
    // session 138): consumed, one action, the Start menu masked, the release kept.
    #[test]
    fn win_e_opens_the_shell_explorer_over_every_window() {
        // Win+E is the Explorer module's, not the kernel's.
        let explorer = unidtk_mod_explorer::create_module();
        register_module_hotkeys(explorer.hotkeys());
        register_module_hotkeys(explorer.hotkeys());
        assert_eq!(list_hotkeys().iter().filter(|entry| entry.id == "win_e").count(), 1, "registered once");
        let (tx, rx) = sync_channel::<String>(8);
        assert!(ACTIONS.set(tx).is_ok(), "only this test owns the action channel");
        TEST_MODIFIERS.with(|slot| slot.set(Some(Modifiers { win: true, ..Modifiers::default() })));
        let callback = |msg| unsafe {
            let record = KBDLLHOOKSTRUCT { vkCode: 0x45 /* VK_E */, scanCode: 18, ..Default::default() };
            keyboard_hook_proc(0, WPARAM(msg as usize), LPARAM(&record as *const _ as isize)).0
        };

        for class in [ForegroundClass::Foreign, ForegroundClass::Desktop, ForegroundClass::Shell] {
            TEST_FOREGROUND.with(|slot| slot.set(Some(class)));
            assert_eq!(callback(WM_KEYDOWN), 1, "Win+E reached Windows, which opens its own Explorer");
            assert_eq!(rx.try_recv().as_deref(), Ok("win_e"));
            assert_eq!(callback(WM_KEYUP), 1, "release of a consumed key leaked");
        }
        assert_eq!(START_MASKS.with(|n| n.get()), 3);

        KEY_OWNERS.with(|keys| *keys.borrow_mut() = [None; 256]);
        TEST_MODIFIERS.with(|slot| slot.set(None));
        TEST_FOREGROUND.with(|slot| slot.set(None));
    }

    #[test]
    fn hotkeys_treat_host_pid_as_shell_and_forward_lossless_keys_via_try_send() {
        set_host_pid(55555);
        assert!(is_host_pid(55555));
        assert!(matches!(classify_foreground_pid(55555, true), ForegroundClass::Shell));
        clear_host_pid(55555);
        assert!(!is_host_pid(55555));

        let (tx, rx) = sync_channel::<crate::host_supervisor::ControlMessage>(16);
        let _sink = install_test_host_sink(tx);

        // Ctrl+A with key_base 'ф' (Russian layout)
        let ev_ctrl_a = translate_and_forward_test_key(
            0x41, 30, false, true, false,
            Modifiers { ctrl: true, ..Modifiers::default() },
            None, Some('ф'), 9,
        );
        assert!(ev_ctrl_a, "focused native host must forward Ctrl+A");

        // Enter key
        assert!(translate_and_forward_test_key(
            0x0D, 28, false, true, false,
            Modifiers::default(),
            None, None, 9,
        ));

        // Escape is forwarded with the host's focus intact: the host decides what it does
        assert!(translate_and_forward_test_key(
            0x1B, 1, false, true, false,
            Modifiers::default(),
            None, None, 9,
        ));

        let msg1 = rx.try_recv().expect("Ctrl+A message");
        match msg1 {
            crate::host_supervisor::ControlMessage::InjectKey { generation, vk, ctrl, key_base, .. } => {
                assert_eq!(generation, 9);
                assert_eq!(vk, 0x41);
                assert!(ctrl);
                assert_eq!(key_base, Some('ф'));
            }
            other => panic!("expected InjectKey for Ctrl+A, got {other:?}"),
        }
        let msg2 = rx.try_recv().expect("Enter message");
        assert!(matches!(msg2, crate::host_supervisor::ControlMessage::InjectKey { vk: 0x0D, .. }));

        // Escape arrives, and no FocusLost runs ahead of it or after it
        let mut saw_escape = false;
        let mut saw_focus_lost = false;
        while let Ok(m) = rx.try_recv() {
            match m {
                crate::host_supervisor::ControlMessage::InjectKey { vk: 0x1B, .. } => saw_escape = true,
                crate::host_supervisor::ControlMessage::FocusLost { .. } => saw_focus_lost = true,
                _ => {}
            }
        }
        assert!(saw_escape, "Escape must forward");
        assert!(!saw_focus_lost, "the host blurs its field itself; a FocusLost would close two layers with one press");
    }

    // K1: clicking a WorkerW child does not restore the Desktop foreground, so the
    // native host's focus report must survive a Foreign foreground; the DOM report
    // keeps its filter.
    #[test]
    fn native_focus_report_survives_a_foreign_foreground() {
        let _guard = crate::host_supervisor::test_lock();
        TEST_FOREGROUND.with(|slot| slot.set(Some(ForegroundClass::Foreign)));
        set_web_input_focus(true).unwrap();
        assert!(!INPUT_FOCUSED.load(Ordering::SeqCst), "the DOM report keeps its Foreign filter");
        set_native_input_focus(true).unwrap();
        assert!(INPUT_FOCUSED.load(Ordering::SeqCst), "the native report is stored raw; the hook gates keys on the live foreground");
        reset_input_focus("test");
        TEST_FOREGROUND.with(|slot| slot.set(None));
    }

    // K5c: AltGr (right Alt alone) types characters; left Alt stays a menu chord.
    #[test]
    fn altgr_types_while_left_alt_stays_a_menu_chord() {
        let _guard = crate::host_supervisor::test_lock();
        let altgr = Modifiers { ralt: true, ..Modifiers::default() };
        let lalt = Modifiers { lalt: true, ..Modifiers::default() };
        assert!(altgr.alt() && altgr.altgr(), "AltGr is reported as alt to the host");
        assert!(text_translation_allowed(altgr, 0x41), "AltGr must reach ToUnicodeEx");
        assert!(!text_translation_allowed(lalt, 0x41), "left Alt is a menu chord");
        assert!(!text_translation_allowed(Modifiers { ctrl: true, ralt: true, ..Modifiers::default() }, 0x41), "Ctrl+Alt stays dropped");
        unsafe {
            assert!(translate_key_strings(0x41, 30, lalt).0.is_none(), "left Alt never produces text");
        }

        // The hook gate: left Alt leaves the key to Windows (focus untouched); AltGr
        // alone enters text routing, which with no key target resets focus instead.
        TEST_FOREGROUND.with(|slot| slot.set(Some(ForegroundClass::Desktop)));
        let callback = |vk, msg| unsafe {
            let record = KBDLLHOOKSTRUCT { vkCode: vk, scanCode: 30, ..Default::default() };
            keyboard_hook_proc(0, WPARAM(msg as usize), LPARAM(&record as *const _ as isize)).0
        };
        INPUT_FOCUSED.store(true, Ordering::SeqCst);
        TEST_MODIFIERS.with(|slot| slot.set(Some(lalt)));
        assert_ne!(callback(0x41, WM_KEYDOWN), 1, "left Alt chord was swallowed");
        assert!(INPUT_FOCUSED.load(Ordering::SeqCst), "left Alt must not enter text routing");
        TEST_MODIFIERS.with(|slot| slot.set(Some(altgr)));
        let _ = callback(0x41, WM_KEYDOWN);
        assert!(!INPUT_FOCUSED.load(Ordering::SeqCst), "AltGr must pass the gate into text routing");
        TEST_MODIFIERS.with(|slot| slot.set(None));
        TEST_FOREGROUND.with(|slot| slot.set(None));

        // InjectKey still carries alt=true for AltGr, with the translated text.
        let (tx, rx) = sync_channel::<crate::host_supervisor::ControlMessage>(4);
        let _sink = install_test_host_sink(tx);
        assert!(translate_and_forward_test_key(
            0x41, 30, false, true, false, altgr, Some("ą".into()), Some('a'), 9,
        ));
        match rx.try_recv().expect("AltGr key message") {
            crate::host_supervisor::ControlMessage::InjectKey { alt, text, .. } => {
                assert!(alt, "the host must see the AltGr modifier");
                assert_eq!(text.as_deref(), Some("ą"));
            }
            other => panic!("expected InjectKey, got {other:?}"),
        }
        reset_input_focus("test");
    }

    #[test]
    fn wheel_flood_coalesces_without_evicting_escape_or_focus_lost() {
        use crate::host_supervisor::ControlMessage;
        let forwarder = ControlForwarder::new();
        for i in 0..500 {
            assert!(forwarder.push(ControlMessage::Wheel {
                generation: 1,
                x: i,
                y: 20,
                delta: 30,
                touchpad: true,
            }));
        }
        assert!(forwarder.push(ControlMessage::FocusLost { generation: 1, input_generation: 7 }));
        assert!(forwarder.push(ControlMessage::PointerOutside { generation: 1 }));
        assert!(matches!(forwarder.pop_blocking(), Some(ControlMessage::FocusLost { input_generation: 7, .. })));
        assert!(matches!(forwarder.pop_blocking(), Some(ControlMessage::PointerOutside { generation: 1 })));
        match forwarder.pop_blocking() {
            Some(ControlMessage::Wheel { generation: 1, x: 499, y: 20, delta: 15_000, touchpad: true }) => {}
            other => panic!("expected coalesced wheel, got {other:?}"),
        }
    }
}
