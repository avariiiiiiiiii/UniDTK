//! UniDTK paths: where the **program** lives and where the **user data** lives.
//!
//! The split follows the Windows convention exactly:
//!
//! * **program**: `C:\Program Files\UniDTK`, holding the executables and native
//!   dependencies (`unidtk.exe`, `udtk.exe`, `vpn-helper.exe`, `unidtk-desktop.exe`,
//!   `unidtk-vpn-core.exe`, DLLs, AI DJ models). The directory is read-only: the application has no
//!   right to write **anything** next to itself;
//! * **data**: `%LOCALAPPDATA%\UniDTK`: databases, logs, cache, the Telegram session,
//!   the music library. Everything mutable lives only here.
//!
//! Why this is a contract and not core knowledge: these are pure functions of the environment,
//! so the core and every module get the same answer. A module does not need to know
//! the layout, and moving the directories affects no module.

use std::path::PathBuf;
use std::sync::OnceLock;

struct AndroidPaths {
    files_dir: PathBuf,
    cache_dir: PathBuf,
    native_lib_dir: PathBuf,
}

static ANDROID_PATHS: OnceLock<AndroidPaths> = OnceLock::new();

/// Installs Android runtime directories (`filesDir`, `cacheDir`, `nativeLibDir`) once from
/// `JNI_OnLoad` before any module or core subsystem reads a path (`r[install.paths-in-one-place]`).
pub fn init_android_paths(files_dir: PathBuf, cache_dir: PathBuf, native_lib_dir: PathBuf) {
    let _ = ANDROID_PATHS.set(AndroidPaths {
        files_dir,
        cache_dir,
        native_lib_dir,
    });
}

/// The program directory: next to `unidtk.exe` on Windows, or `applicationInfo.nativeLibraryDir` on Android.
///
/// It is only **read** from here (DLLs, sing-box, the helper, models). Under Program Files
/// the directory is read-only, so any write here is a design error.
pub fn install_dir() -> PathBuf {
    if let Some(p) = ANDROID_PATHS.get() {
        if !p.native_lib_dir.as_os_str().is_empty() {
            return p.native_lib_dir.clone();
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The user data directory: `%LOCALAPPDATA%\UniDTK` on Windows, or `context.filesDir` on Android.
///
/// Resolved via the Windows known-folder API (`dirs`), not via the `%LOCALAPPDATA%`
/// variable: scheduler tasks launch processes in which this variable is not guaranteed.
pub fn data_dir() -> PathBuf {
    if let Some(p) = ANDROID_PATHS.get() {
        let _ = std::fs::create_dir_all(&p.files_dir);
        return p.files_dir.clone();
    }
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("UniDTK");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Derived data that can be deleted as a whole:
/// `%LOCALAPPDATA%\UniDTK\cache` on Windows, or `context.cacheDir` on Android.
pub fn cache_dir() -> PathBuf {
    if let Some(p) = ANDROID_PATHS.get() {
        let _ = std::fs::create_dir_all(&p.cache_dir);
        return p.cache_dir.clone();
    }
    data_dir().join("cache")
}

/// Logs: `%LOCALAPPDATA%\UniDTK\logs`.
pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

/// The default music library: `%LOCALAPPDATA%\UniDTK\music`.
///
/// The directory can be overridden in the player config (`library_dir`): this is user
/// content, and keeping it strictly inside the application data is the owner's decision,
/// not a Windows requirement.
pub fn music_dir() -> PathBuf {
    data_dir().join("music")
}

/// Models (ONNX for AI DJ), in case the application did not receive them from the installer.
pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

/// On-demand downloaded native runtime libraries (e.g. `onnxruntime.dll` for AI DJ):
/// `%LOCALAPPDATA%\UniDTK\runtime`.
pub fn runtime_dir() -> PathBuf {
    let dir = data_dir().join("runtime");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Staged OTA update installers and manifests: `%LOCALAPPDATA%\UniDTK\updates`.
pub fn updates_dir() -> PathBuf {
    let dir = data_dir().join("updates");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Executable filename of UniDTK's bundled sing-box core.
///
/// Distinct from the upstream `sing-box.exe` filename so third-party VPN daemons
/// (such as Happ's `happd.exe`, which terminates stock `sing-box.exe` processes by
/// filename at logon) cannot kill UniDTK's tunnel.
pub const VPN_CORE_EXE_NAME: &str = "unidtk-vpn-core.exe";

/// The bundled sing-box binary: **only** next to the program.
///
/// There are no fallbacks any more: previously a third candidate was `sing-box.exe` from
/// a third-party program's bundle (`C:\Program Files\FlyFrogLLC\Happ\...`), so our VPN
/// subsystem could silently start on someone else's binary.
/// `unidtk-vpn-core.exe` must arrive with the installer, together with the application.
pub fn singbox_exe() -> PathBuf {
    install_dir().join(VPN_CORE_EXE_NAME)
}

/// The native VPN helper: next to the program, like the other binaries.
/// Scheduler tasks launch it from the same place (elevated).
pub fn vpn_helper_exe() -> PathBuf {
    install_dir().join("vpn-helper.exe")
}

/// Out-of-process lazy TDLib worker executable name (next to `unidtk.exe`).
pub const TG_WORKER_EXE_NAME: &str = "unidtk-tg-worker.exe";

/// Passive view of the data directory path WITHOUT calling create_dir_all or migration.
/// Used by diagnostics to honor the Zero Disk Pollution rule.
pub fn data_dir_view() -> PathBuf {
    if let Some(p) = ANDROID_PATHS.get() {
        return p.files_dir.clone();
    }
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join("UniDTK")
}

/// The canonical lookup for a binary or DLL: checks install_dir, on-demand
/// `%LOCALAPPDATA%\UniDTK\runtime`, target/windows/{release,debug} and checkout `opt/`.
pub fn resolve_binary(name: &str) -> Option<PathBuf> {
    let install = install_dir();
    let direct = install.join(name);
    if direct.is_file() {
        return Some(direct);
    }

    let user_runtime = data_dir_view().join("runtime").join(name);
    if user_runtime.is_file() {
        return Some(user_runtime);
    }

    let mut curr = install;
    for _ in 0..8 {
        for sub in ["target/windows/release", "target/windows/debug"] {
            let p = curr.join(sub).join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        for opt in [
            "opt",
            "opt/singbox",
            "opt/onnxruntime",
            "opt/tdlib-native/win32-x64",
        ] {
            let p = curr.join(opt).join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if name.eq_ignore_ascii_case(VPN_CORE_EXE_NAME) {
            let p = curr.join("opt/singbox/sing-box.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        if !curr.pop() {
            break;
        }
    }
    None
}

/// The canonical lookup for a model or asset file: checks install/models,
/// data/models and opt/models.
pub fn resolve_asset(relative_path: &str) -> Option<PathBuf> {
    let install = install_dir();
    let direct = install.join("models").join(relative_path);
    if direct.is_file() {
        return Some(direct);
    }

    let data = data_dir_view().join("models").join(relative_path);
    if data.is_file() {
        return Some(data);
    }

    let mut curr = install;
    for _ in 0..8 {
        let p = curr.join("opt/models").join(relative_path);
        if p.is_file() {
            return Some(p);
        }
        if !curr.pop() {
            break;
        }
    }
    None
}
