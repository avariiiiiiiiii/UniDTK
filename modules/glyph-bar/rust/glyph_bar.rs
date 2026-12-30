//! Glyph Bar — system master volume for the LED strip.
//!
//! Rust half of the `glyph-bar` vertical slice: logs via `unidtk_api::log` and
//! publishes `system-volume` via `unidtk_api::emit`. No dependency on the kernel
//! crate, none on other modules.
//!
//! Windows reads and writes WASAPI `IAudioEndpointVolume`. Android goes through
//! the `unidtk_api::android_bridge` platform contract (`AudioManager` behind the
//! core's JNI bridge), subscribes to the kernel's `android-volume-changed`
//! event, and keeps a low-frequency poll as a fallback.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::Serialize;

const POLL: Duration = Duration::from_millis(120);
/// Polls between looking up the default device again: about two seconds.
const DEVICE_RECHECK_POLLS: u32 = 16;

/// The Android fallback reading rate. One cheap local JNI integer read costs nothing next to the
/// frames it saves, and at half a second a hardware volume key that the ROM forgot to broadcast
/// still shows on the strip at once; nothing is published unless the value really moved.
#[cfg(target_os = "android")]
const ANDROID_POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemVolume {
    /// 0–100 master level (scalar × 100), independent of mute flag.
    pub level: u8,
    pub muted: bool,
}

pub struct VolumeState {
    stop: Arc<AtomicBool>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl VolumeState {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut threads) = self.threads.lock() {
            for thread in threads.drain(..) {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for VolumeState {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(target_os = "android"))]
pub fn start() -> VolumeState {
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();

    if let Ok(thread) = thread::Builder::new()
        .name("system-volume".to_string())
        .spawn({
            let stop = stop.clone();
            move || poll_loop(stop)
        })
    {
        threads.push(thread);
    }

    VolumeState {
        stop,
        threads: Mutex::new(threads),
    }
}

/// Android: the bridge owns `AudioManager`. Publish the current level at once,
/// forward hardware volume-key broadcasts (`android-volume-changed`, emitted by
/// the kernel from `AudioManager` — `r[modules.contract-only]`, no JNI here),
/// and keep a half-second poll as a fallback for missed broadcasts. The `stop`
/// latch ends the poll and silences the event handler on shutdown.
#[cfg(target_os = "android")]
pub fn start() -> VolumeState {
    let stop = Arc::new(AtomicBool::new(false));

    emit_android_volume();

    let event_stop = stop.clone();
    unidtk_api::subscribe("android-volume-changed", move |_| {
        if event_stop.load(Ordering::Relaxed) {
            return;
        }
        emit_android_volume();
    });

    let mut threads = Vec::new();
    if let Ok(thread) = thread::Builder::new()
        .name("system-volume".to_string())
        .spawn({
            let stop = stop.clone();
            move || android_poll_loop(stop)
        })
    {
        threads.push(thread);
    }

    VolumeState {
        stop,
        threads: Mutex::new(threads),
    }
}

#[cfg(target_os = "android")]
fn android_platform() -> Result<std::sync::Arc<dyn unidtk_api::android_bridge::AndroidPlatform>, String> {
    unidtk_api::android_bridge::platform()
        .ok_or_else(|| "Android platform bridge is not installed".into())
}

#[cfg(target_os = "android")]
fn parse_volume_json(text: &str) -> Result<SystemVolume, String> {
    let parsed: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("volume bridge returned invalid JSON: {error}"))?;
    let level = parsed
        .get("level")
        .and_then(serde_json::Value::as_u64)
        .ok_or("volume bridge returned no level")?;
    let muted = parsed
        .get("muted")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok(SystemVolume {
        level: level.min(100) as u8,
        muted,
    })
}

#[cfg(target_os = "android")]
fn emit_android_volume() {
    match read_volume() {
        Ok(volume) => unidtk_api::emit("system-volume", serde_json::json!(volume)),
        Err(error) => unidtk_api::log(format!("glyph-bar: {error}")),
    }
}

/// Publishes the level the device really holds and answers with it, so a write's
/// caller reports the machine, not an assumption.
#[cfg(target_os = "android")]
fn publish_android_volume() -> Result<SystemVolume, String> {
    let state = read_volume()?;
    unidtk_api::emit("system-volume", serde_json::json!(state));
    Ok(state)
}

/// Fallback poll: re-reads the bridge every [ANDROID_POLL] and publishes only
/// real changes, so a broadcast that an OEM ROM withheld (ColorOS withholds
/// `VOLUME_CHANGED_ACTION` from third-party launchers) heals itself at once.
#[cfg(target_os = "android")]
fn android_poll_loop(stop: Arc<AtomicBool>) {
    let mut last: Option<SystemVolume> = None;
    let mut last_error = false;
    while !stop.load(Ordering::Relaxed) {
        match read_volume() {
            Ok(current) => {
                if last != Some(current) {
                    last = Some(current);
                    unidtk_api::emit("system-volume", serde_json::json!(current));
                }
                last_error = false;
            }
            Err(error) => {
                if !last_error {
                    unidtk_api::log(format!("glyph-bar: volume poll error: {error}"));
                    last_error = true;
                }
            }
        }
        // Interruptible sleep: stop is honored within 100 ms, not after a full poll.
        let slices = (ANDROID_POLL.as_millis() / 100).max(1) as u32;
        for _ in 0..slices {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// One COM session and one endpoint serve every poll; only the default-device
/// lookup repeats, so a change of output device is picked up within seconds.
#[cfg(windows)]
fn poll_loop(stop: Arc<AtomicBool>) {
    let _com = match ComSession::enter() {
        Ok(com) => com,
        Err(error) => {
            unidtk_api::log(format!("glyph-bar: {error}"));
            return;
        }
    };
    let mut endpoint = None;
    let mut polls = 0u32;
    let mut last: Option<SystemVolume> = None;
    while !stop.load(Ordering::Relaxed) {
        if endpoint.is_none() || polls % DEVICE_RECHECK_POLLS == 0 {
            endpoint = match default_endpoint() {
                Ok(current) => Some(current),
                Err(error) => {
                    unidtk_api::log(format!("glyph-bar: volume poll error: {error}"));
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
        }
        polls = polls.wrapping_add(1);
        let reading = endpoint.as_ref().map(read_endpoint).expect("endpoint opened above");
        match reading {
            Ok(current) => {
                if last != Some(current) {
                    last = Some(current);
                    unidtk_api::emit("system-volume", serde_json::json!(current));
                }
            }
            Err(error) => {
                unidtk_api::log(format!("glyph-bar: volume poll error: {error}"));
                endpoint = None;
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        }
        thread::sleep(POLL);
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn poll_loop(_stop: Arc<AtomicBool>) {}

// IPC commands are declared by the kernel, not here: `#[tauri::command]` places
// a `__cmd__<name>` macro at the crate root and must live in the same crate as
// `generate_handler!` (marking it `pub` in a library crate makes the macro
// collide with itself — E0255). The module exposes plain functions; the kernel
// wraps them. That also keeps this crate free of any tauri dependency.

pub fn get_system_volume() -> Result<SystemVolume, String> {
    read_volume()
}

#[cfg(windows)]
pub fn set_system_volume(level: u8) -> Result<SystemVolume, String> {
    let clamped = level.min(100);
    with_endpoint(|endpoint| unsafe {
        // Setting a non-zero level while muted should unmute (OS may keep mute
        // on pure scalar set — clear mute explicitly when raising above 0).
        endpoint
            .SetMasterVolumeLevelScalar(clamped as f32 / 100.0, std::ptr::null())
            .map_err(|e| format!("SetMasterVolumeLevelScalar: {e}"))?;
        if clamped > 0 {
            endpoint
                .SetMute(false, std::ptr::null())
                .map_err(|e| format!("SetMute(false): {e}"))?;
        }
        Ok(())
    })?;
    read_volume()
}

/// Android: write through the bridge, then answer with the resulting state and
/// publish it immediately so the glyph bar reflects the change without waiting
/// for the next broadcast or poll. A refused write publishes the level the
/// device really holds before the error, so the strip never keeps a level that
/// never landed.
#[cfg(target_os = "android")]
pub fn set_system_volume(level: u8) -> Result<SystemVolume, String> {
    let clamped = level.min(100);
    let platform = android_platform()?;
    if !platform.set_volume(clamped as i32) {
        let _ = publish_android_volume();
        let reason = format!(
            "Android refused the volume write to {clamped} % (Do Not Disturb or a fixed-volume policy)"
        );
        unidtk_api::log(format!("glyph-bar: {reason}"));
        return Err(reason);
    }
    // A non-zero index unmutes `STREAM_MUSIC` on Android by itself, so a refused
    // explicit unmute must never discard the level that did land.
    if clamped > 0 && !platform.set_muted(false) {
        unidtk_api::log("glyph-bar: Android refused the unmute; the level itself was applied");
    }
    publish_android_volume()
}

#[cfg(windows)]
pub fn set_system_mute(muted: bool) -> Result<SystemVolume, String> {
    with_endpoint(|endpoint| unsafe {
        endpoint
            .SetMute(muted, std::ptr::null())
            .map_err(|e| format!("SetMute: {e}"))
    })?;
    read_volume()
}

#[cfg(target_os = "android")]
pub fn set_system_mute(muted: bool) -> Result<SystemVolume, String> {
    let platform = android_platform()?;
    if !platform.set_muted(muted) {
        let _ = publish_android_volume();
        let reason = format!("Android refused the mute write ({muted})");
        unidtk_api::log(format!("glyph-bar: {reason}"));
        return Err(reason);
    }
    publish_android_volume()
}

#[cfg(windows)]
fn read_volume() -> Result<SystemVolume, String> {
    with_endpoint(read_endpoint)
}

#[cfg(target_os = "android")]
fn read_volume() -> Result<SystemVolume, String> {
    parse_volume_json(&android_platform()?.get_volume_json())
}

#[cfg(windows)]
fn read_endpoint(endpoint: &windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> Result<SystemVolume, String> {
    unsafe {
        let scalar = endpoint
            .GetMasterVolumeLevelScalar()
            .map_err(|e| format!("GetMasterVolumeLevelScalar: {e}"))?;
        let muted = endpoint
            .GetMute()
            .map_err(|e| format!("GetMute: {e}"))?
            .as_bool();
        let level = (scalar * 100.0).round().clamp(0.0, 100.0) as u8;
        Ok(SystemVolume { level, muted })
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn read_endpoint(_endpoint: &()) -> Result<SystemVolume, String> {
    Err("system volume is only supported on Windows".into())
}

/// COM for the current thread, released on drop if this session started it.
#[cfg(windows)]
struct ComSession {
    initialized: bool,
}

#[cfg(windows)]
impl ComSession {
    fn enter() -> Result<Self, String> {
        use windows::Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
        };
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        }
        Ok(Self { initialized: hr.is_ok() })
    }
}

#[cfg(windows)]
impl Drop for ComSession {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(windows)]
fn default_endpoint() -> Result<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume, String> {
    use windows::Win32::{
        Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator},
        System::Com::{CoCreateInstance, CLSCTX_ALL},
    };
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
        device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("Activate IAudioEndpointVolume: {e}"))
    }
}

#[cfg(windows)]
fn with_endpoint<T>(f: impl FnOnce(&windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume) -> Result<T, String>) -> Result<T, String> {
    let _com = ComSession::enter()?;
    let endpoint = default_endpoint()?;
    f(&endpoint)
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn with_endpoint<T>(_f: impl FnOnce(&()) -> Result<T, String>) -> Result<T, String> {
    Err("system volume is only supported on Windows".into())
}

/// Glyph-bar module: the kernel creates and stops it through the
/// `unidtk-api` contract; its state lives inside the module.
pub struct GlyphBarModule {
    state: std::sync::Mutex<Option<VolumeState>>,
}

impl GlyphBarModule {
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(None),
        }
    }
}

pub fn create_module() -> Box<dyn unidtk_api::Module> {
    Box::new(GlyphBarModule::new())
}

// The writes answer with the resulting state, so the effect is readable, not assumed.
// They are writes although easily undone: whatever changes the machine stays off the
// unauthenticated socket by rule.
unidtk_api::module_commands! {
    impl GlyphBarModule {
        read_only "get_system_volume" "Windows master volume" |this| get_system_volume();
        write "set_system_volume" "Set the master volume, 0 to 100" |this, level: u64| set_system_volume(volume_level(level));
        write "set_system_mute" "Mute or unmute the master volume" |this, muted: bool| set_system_mute(muted);
    }
}

/// Clamps before narrowing: `300 as u8` would wrap to 44, not stop at 100.
fn volume_level(level: u64) -> u8 {
    level.min(100) as u8
}

impl unidtk_api::Module for GlyphBarModule {
    fn id(&self) -> &'static str {
        "glyph-bar"
    }

    fn dependencies(&self) -> &'static [unidtk_api::manifest::ModuleDependency] {
        &[]
    }

    fn init(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        if ctx.is_diagnostic() {
            // Diagnostic mode: check that WASAPI is available without starting a background thread
            let _ = get_system_volume();
            return Ok(());
        }
        if !ctx.enabled() {
            unidtk_api::log("glyph-bar: disabled — volume poll not started");
            return Ok(());
        }
        *self.state.lock().expect("glyph-bar module lock") = Some(start());
        Ok(())
    }

    fn shutdown(&self, _budget: std::time::Duration) -> Result<(), String> {
        if let Some(state) = self.state.lock().expect("glyph-bar module lock").as_ref() {
            state.stop();
        }
        Ok(())
    }

    fn commands(&self) -> &'static [unidtk_api::commands::CommandSpec] {
        Self::COMMANDS
    }

    fn dispatch(&self, cmd: &str, args: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
        self.dispatch_command(cmd, args)
    }

    /// The volume is a reading: only the newest level matters.
    fn state_events(&self) -> &'static [&'static str] {
        &["system-volume"]
    }
}

#[cfg(test)]
mod tests {
    use super::volume_level;

    #[test]
    fn volume_clamps_before_it_narrows() {
        assert_eq!(volume_level(0), 0);
        assert_eq!(volume_level(55), 55);
        assert_eq!(volume_level(100), 100);
        assert_eq!(volume_level(256), 100);
        assert_eq!(volume_level(300), 100);
        assert_eq!(volume_level(u64::MAX), 100);
    }
}
