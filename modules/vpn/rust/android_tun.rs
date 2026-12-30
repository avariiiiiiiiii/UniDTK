//! The Android half of the tunnel (`r[modules.vertical-slice]`, `r[kernel.core-invisible]`).
//!
//! On Windows this module owns the whole engine lifetime itself: it registers elevated
//! scheduled tasks, spawns `unidtk-vpn-core.exe` and watches its adapter. Android has no
//! such freedom — only a `VpnService` may create a TUN device, and the OS grants that
//! through a consent dialog. So the split is:
//!
//! * `UniDtkVpnService.kt` owns consent, the `VpnService.Builder` device (`172.19.0.1/30`,
//!   MTU 1280, DNS `172.19.0.2`, `addDisallowedApplication` for our own package) and the
//!   foreground lifetime;
//! * this file owns the engine: the bundled `libunidtk_vpn_core.so` is `dlopen`ed at
//!   runtime (the Go core exports a plain C ABI, so no bindgen and no extra crate), the
//!   pre-opened descriptor is handed to it, and every socket that must leave the device
//!   outside the tunnel is passed back to the service through the `protect` callback.
//!
//! The core is reached through two contracts, both in `unidtk_api::android_bridge`
//! (`r[modules.contract-only]`): the module *registers* the `start`/`stop` hooks the
//! service calls through JNI, and the module *calls* the platform to ask for a tunnel.
//! `core/` therefore knows nothing about this crate, and this crate knows nothing about
//! JNI.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

use unidtk_api::android_bridge::{self, ProtectSocketFn, VpnCoreStartFn, VpnCoreStopFn};

/// The bundled engine, packaged in the APK as `lib/arm64-v8a/libunidtk_vpn_core.so` and
/// therefore present in `paths::install_dir()` (`applicationInfo.nativeLibraryDir`).
pub(super) const CORE_LIB_FILE: &str = "libunidtk_vpn_core.so";

/// The device the service builds, mirrored here so the config, the readiness check and
/// `UniDtkVpnService.kt` cannot drift apart.
pub(super) const TUN_ADDRESS: &str = "172.19.0.1";
pub(super) const TUN_ADDRESS_CIDR: &str = "172.19.0.1/30";
pub(super) const TUN_MTU: u32 = 1280;

/// What this device calls itself in a provider's device list: the product, not a maker's
/// name for hardware that does not exist.
pub(super) const DEVICE_MODEL: &str = "UniDTK Tablet";

/// The IANA interface type of a tunnel adapter (`IF_TYPE_TUNNEL`), for the synthetic
/// adapter entry the readiness checks read on Android.
pub(super) const TUN_IF_TYPE: u32 = 131;

/// How many bytes of the engine's error text a failed start may report.
const ERR_CAP: usize = 512;

// ─── The C ABI of `libunidtk_vpn_core.so` ───────────────────────────────────

/// `int (*)(int fd)`: **0 means the socket was protected**, non-zero means it was not.
type ProtectFn = unsafe extern "C" fn(c_int) -> c_int;
type CoreStart = unsafe extern "C" fn(*const c_char, c_int, Option<ProtectFn>, *mut c_char, c_int) -> c_int;
type CoreStop = unsafe extern "C" fn() -> c_int;
type CoreIsRunning = unsafe extern "C" fn() -> c_int;
type CoreVersion = unsafe extern "C" fn() -> *const c_char;

/// The symbols the module uses. The `dlopen` handle itself is deliberately not kept: the
/// mapping stays open for the life of the process (we never `dlclose`), and an engine
/// reloaded between sessions would re-run its initialisation for nothing.
struct Core {
    start: CoreStart,
    stop: CoreStop,
    is_running: CoreIsRunning,
}

// SAFETY: the three fields are plain C function pointers living for the whole process.
unsafe impl Send for Core {}
unsafe impl Sync for Core {}

static CORE: OnceLock<Option<Core>> = OnceLock::new();

/// The live session's socket callback, owned by the service through JNI until the engine
/// stops. `Mutex` rather than `RwLock`: the trampoline calls it from the core's own
/// goroutines and never re-enters this module.
static PROTECT: Mutex<Option<ProtectSocketFn>> = Mutex::new(None);

fn core() -> Option<&'static Core> {
    CORE.get_or_init(load).as_ref()
}

/// True when the engine library was found and its ABI resolved: what a connect needs
/// before it may even write a config.
pub(super) fn core_available() -> bool {
    core().is_some()
}

fn load() -> Option<Core> {
    let mut last_error = String::new();
    let mut handle = std::ptr::null_mut();
    // Next to the app first (the APK's `lib/<abi>/`), then the bare soname: the loader
    // also searches `nativeLibraryDir`, so either spelling finds the bundled library.
    let bundled = unidtk_api::paths::install_dir().join(CORE_LIB_FILE);
    for candidate in [Some(bundled.as_path()), None] {
        let opened = match candidate {
            Some(path) => {
                let Some(path) = CString::new(path.to_string_lossy().as_bytes()).ok() else {
                    continue;
                };
                // SAFETY: a NUL-terminated path this process owns; `RTLD_NOW` resolves every
                // symbol up front so a broken build fails here, not mid-tunnel.
                unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }
            }
            None => {
                let Ok(name) = CString::new(CORE_LIB_FILE) else {
                    continue;
                };
                unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }
            }
        };
        if !opened.is_null() {
            handle = opened;
            break;
        }
        last_error = last_loader_error();
    }
    if handle.is_null() {
        unidtk_api::log(format!(
            "vpn: {CORE_LIB_FILE} not loaded: {}",
            if last_error.is_empty() { "not found" } else { last_error.as_str() }
        ));
        return None;
    }
    let start = symbol(handle, c"unidtk_vpn_start");
    let stop = symbol(handle, c"unidtk_vpn_stop");
    let is_running = symbol(handle, c"unidtk_vpn_is_running");
    let (Some(start), Some(stop), Some(is_running)) = (start, stop, is_running) else {
        unidtk_api::log(format!("vpn: {CORE_LIB_FILE} does not export the VPN core ABI"));
        return None;
    };
    let version = symbol::<CoreVersion>(handle, c"unidtk_vpn_version")
        .map(|version| unsafe { text(version()) })
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".into());
    unidtk_api::log(format!("vpn: {CORE_LIB_FILE} loaded (engine version {version})"));
    // SAFETY: each address was just resolved from this library's own dynamic symbol table
    // and is transmuted to the one signature the ABI documents.
    Some(Core {
        start: unsafe { std::mem::transmute::<*mut c_void, CoreStart>(start) },
        stop: unsafe { std::mem::transmute::<*mut c_void, CoreStop>(stop) },
        is_running: unsafe { std::mem::transmute::<*mut c_void, CoreIsRunning>(is_running) },
    })
}

fn symbol<T>(handle: *mut c_void, name: &CStr) -> Option<T> {
    // SAFETY: `handle` came from `dlopen`; `dlsym` only reads the library's symbol table.
    let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if found.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&found) })
    }
}

fn last_loader_error() -> String {
    // SAFETY: `dlerror` hands over the loader's own NUL-terminated message (or null).
    unsafe { text(libc::dlerror() as *const c_char) }
}

/// A C string the library handed over, or nothing when the pointer is null.
unsafe fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    CStr::from_ptr(pointer).to_string_lossy().trim().to_string()
}

/// The bytes of a `char*` buffer the core filled, up to its first NUL.
fn buffer_text(buffer: &[u8]) -> String {
    let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).trim().to_string()
}

// ─── The protect callback ───────────────────────────────────────────────────

/// Every socket the engine opens outside the tunnel goes through here: the service's
/// `protect(fd)` marks it so Android routes it over the real network instead of back into
/// the TUN we just created. The C ABI is inverted (`0` = protected), which is the one
/// detail that silently black-holes the whole tunnel when it is missed.
extern "C" fn protect_trampoline(fd: c_int) -> c_int {
    let guard = PROTECT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match guard.as_ref() {
        Some(protect) if protect(fd) => 0,
        // No callback means nobody can vouch for this socket: report the failure the way
        // the ABI asks for it rather than letting the packet loop into our own TUN.
        _ => -1,
    }
}

fn store_protect(protect: ProtectSocketFn) {
    *PROTECT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(protect);
}

fn clear_protect() {
    *PROTECT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

// ─── Hooks the service calls through JNI ────────────────────────────────────

/// Starts the engine against the descriptor the service already established. Called by
/// `core/kernel` from `UniDtkVpnService.nativeStartVpnCore`, on the service's main thread:
/// it must return quickly, so the work it does is one C call.
fn start_core(config_json: &str, tun_fd: i32, protect: ProtectSocketFn) -> Result<(), String> {
    let Some(core) = core() else {
        return Err(format!("{CORE_LIB_FILE} is not loaded"));
    };
    let config = CString::new(config_json)
        .map_err(|_| "the VPN config carries an interior NUL byte".to_string())?;
    let mut err_buf = vec![0u8; ERR_CAP];
    store_protect(protect);
    // SAFETY: `config` outlives the call, `tun_fd` is the service's established descriptor,
    // the trampoline is `extern "C"` with the documented signature, and `err_buf` is a
    // writable buffer of exactly the capacity passed alongside it.
    let code = unsafe {
        (core.start)(
            config.as_ptr(),
            tun_fd,
            Some(protect_trampoline),
            err_buf.as_mut_ptr().cast(),
            err_buf.len() as c_int,
        )
    };
    if code == 0 {
        unidtk_api::log(format!("vpn: the Android engine started on tun fd {tun_fd}"));
        return Ok(());
    }
    clear_protect();
    let reason = buffer_text(&err_buf);
    let reason = if reason.is_empty() {
        format!("the VPN engine refused to start (code {code})")
    } else {
        reason
    };
    Err(reason)
}

fn stop_core() {
    if let Some(core) = core() {
        // SAFETY: the engine's own stop entry point; idempotent and safe to call when
        // nothing is running.
        let code = unsafe { (core.stop)() };
        if code != 0 {
            unidtk_api::log(format!("vpn: the Android engine stop reported code {code}"));
        }
    }
    clear_protect();
}

/// Registers the engine hooks exactly once, during `VpnModule::init`. The kernel keeps the
/// first pair it is given, so a second call is a no-op by design.
pub(super) fn register_hooks() {
    let start: Arc<VpnCoreStartFn> = Arc::new(|config_json: &str, tun_fd: i32, protect: ProtectSocketFn| {
        start_core(config_json, tun_fd, protect)
    });
    let stop: Arc<VpnCoreStopFn> = Arc::new(stop_core);
    android_bridge::register_vpn_core_hooks(start, stop);
}

// ─── Asking the platform for a tunnel ──────────────────────────────────────

/// How the platform answered a start request.
pub(super) enum StartOutcome {
    /// The service took the config and is establishing the device: readiness follows.
    Started,
    /// The system dialog is up; the service starts the same config once the person
    /// grants access, so the tunnel can still come up after this connect returns.
    ConsentRequired,
}

fn platform() -> Result<Arc<dyn android_bridge::AndroidPlatform>, String> {
    android_bridge::platform().ok_or_else(|| "the Android platform bridge is not installed".to_string())
}

/// Hands the config to the platform, which either starts `UniDtkVpnService` or raises the
/// system consent dialog first.
pub(super) fn start_tunnel(config_json: &str) -> Result<StartOutcome, String> {
    match platform()?.start_vpn(config_json).trim() {
        "ok" => Ok(StartOutcome::Started),
        "consent_required" => Ok(StartOutcome::ConsentRequired),
        other => {
            let reason = other.strip_prefix("error:").unwrap_or(other).trim();
            Err(if reason.is_empty() {
                "the system refused to start the VPN service".to_string()
            } else {
                reason.to_string()
            })
        }
    }
}

/// Tears the service down, which stops the engine and closes the descriptor.
pub(super) fn stop_tunnel() -> Result<(), String> {
    match platform()?.stop_vpn().trim() {
        "ok" => Ok(()),
        other => {
            let reason = other.strip_prefix("error:").unwrap_or(other).trim();
            Err(if reason.is_empty() {
                "the system refused to stop the VPN service".to_string()
            } else {
                reason.to_string()
            })
        }
    }
}

/// True while a device is established and the engine owns it.
pub(super) fn is_running() -> bool {
    android_bridge::platform().is_some_and(|platform| platform.is_vpn_running())
}

/// The engine's own answer, which a failed connect logs next to the platform's.
pub(super) fn engine_reports_running() -> bool {
    core().is_some_and(|core| unsafe { (core.is_running)() } != 0)
}

// ─── The sing-box inbound the service's device needs ───────────────────────

/// The TUN inbound for Android. It describes the device `VpnService.Builder` already
/// created, so it must not claim ownership of anything the service owns: no
/// `interface_name`, no `auto_route`, no `strict_route` (`VpnService.Builder.addRoute`
/// installed the default route and its DNS `172.19.0.2`, and the pre-opened descriptor is
/// the device). `gvisor` is the stack whose userspace TCP/IP needs no `/dev/net/tun` ioctls
/// of its own, and the config's `hijack-dns` rule picks the queries to that DNS up.
pub(super) fn tun_inbound() -> serde_json::Value {
    serde_json::json!({
        "type": "tun",
        "tag": "tun-in",
        "address": [TUN_ADDRESS_CIDR],
        "mtu": TUN_MTU,
        "auto_route": false,
        "strict_route": false,
        "stack": "gvisor",
        // Cap the UDP NAT table for one handheld, as the desktop config does.
        "udp_nat_max": 256
    })
}
