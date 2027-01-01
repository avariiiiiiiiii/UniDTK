//! Platform bridge contract for Android (`r[modules.contract-only]`, `r[kernel.core-invisible]`).
//!
//! All JNI interaction with `com.unidtk.launcher.UniDtkBridge` and `UniDtkVpnService` lives
//! inside the core (`core/kernel/android_bridge.rs`). Modules never depend on JNI or the
//! kernel crate; they call the trait installed here once at process startup.

use std::sync::{Arc, OnceLock};

/// Cross-module platform services implemented by the Android core via JNI.
pub trait AndroidPlatform: Send + Sync {
    /// JSON `{ "filesDir", "cacheDir", "nativeLibDir", "externalStorageDir" }`.
    fn paths_json(&self) -> String;

    // -- Launcher apps --
    /// JSON array `[{"name","packageName","activityName","component"}]`.
    fn list_apps_json(&self) -> String;
    /// Monotonic counter incremented when packages are added/removed/updated.
    fn apps_revision(&self) -> u64;
    /// `[width:u32 LE][height:u32 LE][RGBA pixels]`.
    fn app_icon_rgba(&self, component: &str, size_px: u32) -> Option<Vec<u8>>;
    fn launch_app(&self, component: &str) -> bool;
    fn open_app_info(&self, package: &str) -> bool;
    fn uninstall_app(&self, package: &str) -> bool;

    // -- Volume (glyph-bar) --
    /// JSON `{"level": 0..100, "muted": bool}`.
    fn get_volume_json(&self) -> String;
    fn set_volume(&self, level: i32) -> bool;
    fn set_muted(&self, muted: bool) -> bool;

    // -- Network & Location (micrographics, desktop online state) --
    /// JSON `{"connected": bool, "kind": "wifi"|"cellular"|"ethernet"|"none", "name": "..."}`.
    fn get_network_json(&self) -> String;
    /// JSON `{"ok": true, "lat": f64, "lon": f64}` or `{"ok": false}`.
    fn get_location_json(&self) -> String;

    // -- Wallpaper (desktop glass backdrop & Look pane) --
    /// PNG bytes of custom wallpaper or live system wallpaper.
    fn get_wallpaper_bytes(&self) -> Option<Vec<u8>>;
    fn pick_custom_wallpaper(&self) -> bool;
    fn clear_custom_wallpaper(&self) -> bool;

    // -- Files & Clipboard (explorer) --
    fn open_file_external(&self, path: &str) -> bool;
    fn has_all_files_access(&self) -> bool;
    fn request_all_files_access(&self) -> bool;
    fn get_clipboard_text(&self) -> String;
    fn set_clipboard_text(&self, text: &str) -> bool;

    // -- OTA updates (self-update) --
    /// Version code of the installed launcher package, 0 when unreadable.
    fn app_version_code(&self) -> u32 {
        0
    }
    /// Whether the user granted "Install unknown apps" for this package (API 26+; true below).
    fn can_request_package_installs(&self) -> bool {
        false
    }
    /// Installs a staged APK that lives under the app's filesDir or cacheDir.
    /// Ok("ok") / Ok("permission_required") / Err("error:...") from the Kotlin bridge.
    fn install_apk(&self, _path: &str) -> Result<String, String> {
        Err("APK install is unavailable".into())
    }

    // -- VPN (modules/vpn) --
    /// Returns `"ok"`, `"consent_required"`, or `"error:..."`.
    fn start_vpn(&self, config_json: &str) -> String;
    fn stop_vpn(&self) -> String;
    fn is_vpn_running(&self) -> bool;

    // -- Media session (modules/mp3-player) --
    fn update_media_playback(
        &self,
        title: &str,
        artist: &str,
        playing: bool,
        duration_ms: i64,
        position_ms: i64,
    );
    fn stop_media_service(&self);
}

static PLATFORM: OnceLock<Arc<dyn AndroidPlatform>> = OnceLock::new();

/// Installed once by the Android core at startup before module initialization.
pub fn install_platform(platform: Arc<dyn AndroidPlatform>) {
    let _ = PLATFORM.set(platform);
}

/// Returns the installed Android platform bridge, or `None` on non-Android hosts.
pub fn platform() -> Option<Arc<dyn AndroidPlatform>> {
    PLATFORM.get().cloned()
}

// ---------------------------------------------------------------------------
// VPN native core hooks (registered by `modules/vpn/rust`, invoked by
// `core/kernel/android_bridge.rs` from `UniDtkVpnService.nativeStartVpnCore`).
// Keeps `core/kernel` 100% module-agnostic (`r[kernel.core-invisible]`).
// ---------------------------------------------------------------------------

pub type ProtectSocketFn = Box<dyn Fn(i32) -> bool + Send + Sync>;
pub type VpnCoreStartFn =
    dyn Fn(&str, i32, ProtectSocketFn) -> Result<(), String> + Send + Sync;
pub type VpnCoreStopFn = dyn Fn() + Send + Sync;

struct VpnCoreHooks {
    start: Arc<VpnCoreStartFn>,
    stop: Arc<VpnCoreStopFn>,
}

static VPN_CORE_HOOKS: OnceLock<VpnCoreHooks> = OnceLock::new();

pub fn register_vpn_core_hooks(start: Arc<VpnCoreStartFn>, stop: Arc<VpnCoreStopFn>) {
    let _ = VPN_CORE_HOOKS.set(VpnCoreHooks { start, stop });
}

pub fn invoke_vpn_core_start(
    config_json: &str,
    tun_fd: i32,
    protect: ProtectSocketFn,
) -> Result<(), String> {
    match VPN_CORE_HOOKS.get() {
        Some(hooks) => (hooks.start)(config_json, tun_fd, protect),
        None => Err("VPN core hooks not registered".into()),
    }
}

pub fn invoke_vpn_core_stop() {
    if let Some(hooks) = VPN_CORE_HOOKS.get() {
        (hooks.stop)();
    }
}
