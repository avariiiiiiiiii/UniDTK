//! `unidtk-kernel`: the single shared microkernel library compiled once for both
//! Windows (`core/kernel/main.rs` -> `unidtk.exe`) and Android (`core/ui/android_main.rs`
//! -> `libunidtk_android.so`).
//!
//! All cross-platform kernel subsystems live directly in `core/kernel/*.rs` and are declared
//! once here; OS-specific implementations live under `core/kernel/platform/{windows,android}/`.

// Every module lives behind the `unidtk-api` contract as a real crate: the
// kernel depends on them as Cargo packages instead of including their sources.
#[cfg(windows)]
pub(crate) use unidtk_mod_explorer as explorer;
#[cfg(windows)]
pub(crate) use unidtk_mod_micrographics as micrographics;

mod command_inventory;
mod desk_layout;
mod events;
mod explorer_migration;
mod ipc;
mod library_migration;
mod log_store;
mod logging;
mod module_db;
mod module_settings;
mod module_store;
mod module_table;
mod ota_manifest;
mod panic_hook;
pub mod platform;
pub mod registry;
mod shell_db;
mod unidtk_db;

pub(crate) use platform::{
    host_supervisor, hotkeys, kernel_app, start_menu, updater, weather_location, ws,
};
#[cfg(windows)]
pub(crate) use platform::{cli_bridge, input, layout, network, shutdown, touchpad};

pub use kernel_app::KernelHandle;

#[cfg(windows)]
pub(crate) use platform::entry::{app_shutdown, trigger_display_change};
pub(crate) use platform::entry::{
    clipboard_shortcuts, is_shutting_down, log_line, open_explorer_at, open_path_at,
    pick_shortcut_target_with, quit_with,
};

#[cfg(target_os = "android")]
pub use platform::entry::{
    boot_android, init_jni, AndroidEventCallbackFn, AndroidKernelDispatchFn, AndroidKernelHooks,
    AndroidKernelSubToggleFn, AndroidKernelSubscribeFn,
};
#[cfg(windows)]
pub use platform::entry::run_windows;

use std::sync::{Arc, Mutex, OnceLock};

use crate::unidtk_db::UniDtkDatabase;

/// Native Rune is the sole desktop host across all supported platforms.
pub(crate) fn is_native_host() -> bool {
    true
}

pub(crate) static MODULE_SWITCH: Mutex<()> = Mutex::new(());

pub(crate) fn store_factory() -> Arc<dyn unidtk_api::StoreFactory> {
    static FACTORY: OnceLock<Arc<dyn unidtk_api::StoreFactory>> = OnceLock::new();
    FACTORY
        .get_or_init(|| Arc::new(crate::module_store::RedbStoreFactory::new()))
        .clone()
}

struct NoopModuleDb;

impl unidtk_api::ModuleDb for NoopModuleDb {
    fn kv_get(&self, _key: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }

    fn kv_set(&self, _key: &str, _value: &[u8]) -> Result<(), String> {
        Err("module db unavailable (no redb)".to_string())
    }

    fn kv_remove(&self, _key: &str) -> Result<(), String> {
        Err("module db unavailable (no redb)".to_string())
    }

    fn kv_list(&self, _prefix: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        Ok(Vec::new())
    }
}

pub(crate) fn module_context(
    app: &KernelHandle,
    module: &Arc<dyn unidtk_api::Module>,
    enabled: bool,
) -> unidtk_api::ModuleContext {
    let module_id = unidtk_api::ModuleId::new(module.id());
    let shared = app.db();
    let db: Arc<dyn unidtk_api::ModuleDb> = match &shared {
        Some(shared) => Arc::new(crate::module_db::RedbModuleDb::new(
            shared.raw_db(),
            &module_id,
        )),
        None => Arc::new(NoopModuleDb),
    };
    let context = unidtk_api::ModuleContext::new(module_id, db)
        .with_host(Arc::new(app.clone()))
        .with_store_factory(store_factory())
        .with_enabled(enabled);
    match shared {
        Some(shared) => context.with_settings(Arc::new(
            crate::module_settings::KernelSettings::new(shared.raw_db(), module),
        )),
        None => context,
    }
}

pub(crate) fn apply_module_enabled(
    app: &KernelHandle,
    db: &UniDtkDatabase,
    id: &str,
    enabled: bool,
) -> Result<(), String> {
    let _switch = MODULE_SWITCH
        .lock()
        .map_err(|_| "module switch lock poisoned".to_string())?;
    if is_shutting_down() {
        return Err("the application is shutting down".to_string());
    }
    let registry = app.registry().ok_or("modules are not started yet")?;
    let module = registry
        .get(id)
        .ok_or_else(|| format!("unknown module: {id}"))?;
    let mut disabled = db.get_disabled_modules_or_reset(|why| {
        log_line(format!(
            "module {id}: the stored disabled list is damaged ({why}); starting a new one"
        ));
    })?;
    if enabled {
        module.resume(module_context(app, module, true))?;
    } else {
        module.suspend()?;
    }
    // The module's hotkeys follow its enabled state: a disabled module's keys stay
    // with Windows. Module-agnostic — any module's specs, never a named module
    // (`r[kernel.core-invisible]`).
    #[cfg(windows)]
    crate::hotkeys::set_module_hotkeys_enabled(module.hotkeys(), enabled);
    disabled.retain(|m| m != id);
    if !enabled {
        disabled.push(id.to_string());
    }
    db.set_disabled_modules(&disabled)?;
    log_line(format!("module {id}: {}", if enabled { "on" } else { "off" }));
    Ok(())
}

/// Splits a log line at character boundaries no wider than `width` bytes (used by Android
/// `logcat`, which truncates single records past ~4 KiB).
#[cfg(any(target_os = "android", test))]
pub(crate) fn split_log_line(text: &str, width: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while rest.len() > width {
        let mut cut = width;
        while cut > 0 && !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == 0 {
            break;
        }
        pieces.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    pieces.push(rest);
    pieces
}

#[cfg(test)]
mod log_line_tests {
    use super::split_log_line;

    #[test]
    fn a_short_line_travels_as_one_piece() {
        assert_eq!(
            split_log_line("android kernel: ready", 3_500),
            vec!["android kernel: ready"]
        );
    }

    #[test]
    fn a_long_line_splits_on_character_boundaries() {
        // 2 000 Cyrillic letters are 4 000 bytes, so the cut must land inside a character.
        let text = "ё".repeat(2_000);
        let pieces = split_log_line(&text, 3_500);
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|piece| piece.len() <= 3_500));
        assert!(pieces.iter().all(|piece| piece.chars().all(|ch| ch == 'ё')));
        assert_eq!(pieces.concat(), text);
    }
}
