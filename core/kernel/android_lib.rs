//! `libunidtk_android.so`: single-process Android launcher entry point combining the in-process
//! UniDTK kernel (`redb`, `LogStore`, `Registry`, `events`, `IpcServer`) with the native Rune
//! desktop shell (`unidtk-shell`) and all module slices.
//!
//! On non-Android targets this library compiles empty so `toolchain/Cargo.toml` stays a single
//! unified manifest for both Windows and Android.

#![cfg_attr(not(target_os = "android"), allow(dead_code, unused_imports))]

#[cfg(target_os = "android")]
mod android_bridge;
#[cfg(target_os = "android")]
mod command_inventory;
#[cfg(target_os = "android")]
mod desk_layout;
#[cfg(target_os = "android")]
mod events;
#[cfg(target_os = "android")]
mod explorer_migration;
#[cfg(target_os = "android")]
mod ipc;
#[cfg(target_os = "android")]
#[path = "kernel_app_android.rs"]
mod kernel_app;
#[cfg(target_os = "android")]
mod library_migration;
#[cfg(target_os = "android")]
mod log_store;
#[cfg(target_os = "android")]
mod logging;
#[cfg(target_os = "android")]
mod module_db;
#[cfg(target_os = "android")]
mod module_settings;
#[cfg(target_os = "android")]
mod module_store;
#[cfg(target_os = "android")]
mod module_table;
#[cfg(target_os = "android")]
mod panic_hook;
#[cfg(target_os = "android")]
pub mod registry;
#[cfg(target_os = "android")]
mod shell_db;
#[cfg(target_os = "android")]
#[path = "start_menu_android.rs"]
mod start_menu;
#[cfg(target_os = "android")]
mod unidtk_db;

#[cfg(target_os = "android")]
pub use kernel_app::KernelHandle;

#[cfg(target_os = "android")]
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(target_os = "android")]
use std::time::Duration;
#[cfg(target_os = "android")]
use serde_json::{json, Value};
#[cfg(target_os = "android")]
use crate::log_store::LogStore;
#[cfg(target_os = "android")]
use crate::unidtk_db::UniDtkDatabase;

/// One log record: the file the kernel keeps, and the same line in `logcat`.
///
/// A release APK is not debuggable, so `run-as` cannot open `unidtk.log`: logcat is the only
/// window onto a live device, and it is what `udtk logs -android` reads. Every kernel, module and
/// Rune line goes through here, so a boot, a module failure or a refused volume write is visible
/// without a debug build.
#[cfg(target_os = "android")]
pub(crate) fn log_line(message: impl AsRef<str>) {
    let msg = message.as_ref();
    logging::log_backend("unidtk", msg);
    logcat(msg);
}

/// The `logcat` half of [`log_line`], tagged `UniDTK` (the tag `udtk logs -android` filters on).
#[cfg(target_os = "android")]
fn logcat(message: &str) {
    /// `ANDROID_LOG_INFO` from `<android/log.h>`.
    const ANDROID_LOG_INFO: std::ffi::c_int = 4;
    /// logcat drops everything past ~4 KiB of one record, so a long line is split, not cut.
    const CHUNK: usize = 3_500;
    // An interior NUL would make `CString::new` fail and the whole line vanish without a trace;
    // a space keeps the message readable instead.
    let sanitized = message.replace('\0', " ");
    let text = sanitized.trim_end_matches(['\r', '\n']);
    if text.is_empty() {
        return;
    }
    let Ok(tag) = std::ffi::CString::new("UniDTK") else {
        return;
    };
    for piece in split_log_line(text, CHUNK) {
        let Ok(line) = std::ffi::CString::new(piece) else {
            continue;
        };
        unsafe {
            rune_core::android_ffi::__android_log_write(ANDROID_LOG_INFO, tag.as_ptr(), line.as_ptr());
        }
    }
}

/// Splits a log line at character boundaries no wider than `width` bytes: logcat cuts a record
/// past roughly 4 KiB, and half a Cyrillic letter would arrive as mojibake.
#[cfg(any(target_os = "android", test))]
fn split_log_line(text: &str, width: usize) -> Vec<&str> {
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

#[cfg(target_os = "android")]
pub(crate) fn is_native_host() -> bool {
    true
}

#[cfg(target_os = "android")]
pub(crate) fn is_shutting_down() -> bool {
    false
}

#[cfg(target_os = "android")]
pub(crate) mod ws {
    pub fn port() -> Option<u16> {
        None
    }
    pub fn new_token() -> String {
        "android-inproc".into()
    }
    pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

#[cfg(target_os = "android")]
pub(crate) mod hotkeys {
    pub fn set_native_input_focus(_focused: bool) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(target_os = "android")]
pub(crate) mod weather_location {
    use crate::KernelHandle;
    pub fn request(_app: KernelHandle) -> Result<serde_json::Value, String> {
        Ok(serde_json::json!({ "granted": true, "platform": "android" }))
    }
}

#[cfg(target_os = "android")]
pub(crate) mod updater {
    use crate::unidtk_db::UniDtkDatabase;
    pub const EVENT: &str = "ota-state";

    #[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct OtaConfig {
        #[serde(default)]
        pub auto_check: bool,
        #[serde(default)]
        pub last_checked_at: i64,
    }

    impl Default for OtaConfig {
        fn default() -> Self {
            Self {
                auto_check: false,
                last_checked_at: 0,
            }
        }
    }

    pub fn status() -> serde_json::Value {
        serde_json::json!({
            "phase": "idle",
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "autoCheck": false,
            "platform": "android",
        })
    }
    pub fn check_now(_db: Option<&UniDtkDatabase>) -> Result<serde_json::Value, String> {
        Ok(status())
    }
    pub fn download_now() -> Result<serde_json::Value, String> {
        Err("OTA updates are handled via APK install on Android".into())
    }
    pub fn install_now() -> Result<serde_json::Value, String> {
        Err("OTA updates are handled via APK install on Android".into())
    }
    pub fn set_config(
        _db: &UniDtkDatabase,
        _auto_check: Option<bool>,
    ) -> Result<serde_json::Value, String> {
        Ok(status())
    }
}

#[cfg(target_os = "android")]
pub(crate) mod host_supervisor {
    use serde_json::{json, Value};

    #[derive(Clone, Default)]
    pub struct RuntimeSnapshot {
        pub active: bool,
        pub pid: Option<u32>,
        pub generation: u64,
        pub instance_nonce: String,
        pub inspector_port: Option<u16>,
        pub attached: bool,
        pub ready: bool,
        pub phase: &'static str,
    }

    #[derive(Clone, Copy)]
    pub struct SupervisorStatus {
        pub pid: Option<u32>,
        pub generation: u64,
        pub running: bool,
    }

    pub fn runtime_snapshot() -> RuntimeSnapshot {
        RuntimeSnapshot {
            active: true,
            pid: Some(std::process::id()),
            generation: 1,
            instance_nonce: "android".into(),
            inspector_port: None,
            attached: true,
            ready: true,
            phase: "ready",
        }
    }

    pub fn status() -> SupervisorStatus {
        SupervisorStatus {
            pid: Some(std::process::id()),
            generation: 1,
            running: true,
        }
    }

    pub fn register_host(
        _pid: u32,
        _generation: u64,
        _nonce: &str,
        _port: u16,
        _attached: bool,
        _ready: bool,
    ) -> Result<Value, String> {
        Ok(json!({ "ok": true, "platform": "android" }))
    }
}

#[cfg(target_os = "android")]
struct NoopModuleDb;

#[cfg(target_os = "android")]
impl unidtk_api::ModuleDb for NoopModuleDb {
    fn kv_get(&self, _key: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    fn kv_set(&self, _key: &str, _value: &[u8]) -> Result<(), String> {
        Ok(())
    }
    fn kv_remove(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }
    fn kv_list(&self, _prefix: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        Ok(Vec::new())
    }
}

#[cfg(target_os = "android")]
fn store_factory() -> Arc<dyn unidtk_api::StoreFactory> {
    static FACTORY: OnceLock<Arc<dyn unidtk_api::StoreFactory>> = OnceLock::new();
    FACTORY
        .get_or_init(|| Arc::new(module_store::RedbStoreFactory::new()))
        .clone()
}

#[cfg(target_os = "android")]
fn module_context(
    app: &KernelHandle,
    module: &Arc<dyn unidtk_api::Module>,
    enabled: bool,
) -> unidtk_api::ModuleContext {
    let module_id = unidtk_api::ModuleId::new(module.id());
    let shared = app.db();
    let db: Arc<dyn unidtk_api::ModuleDb> = match &shared {
        Some(shared) => Arc::new(module_db::RedbModuleDb::new(shared.raw_db(), &module_id)),
        None => Arc::new(NoopModuleDb),
    };
    let context = unidtk_api::ModuleContext::new(module_id, db)
        .with_host(Arc::new(app.clone()))
        .with_store_factory(store_factory())
        .with_enabled(enabled);
    match shared {
        Some(shared) => context.with_settings(Arc::new(
            module_settings::KernelSettings::new(shared.raw_db(), module),
        )),
        None => context,
    }
}

#[cfg(target_os = "android")]
static MODULE_SWITCH: Mutex<()> = Mutex::new(());

#[cfg(target_os = "android")]
pub(crate) fn apply_module_enabled(
    app: &KernelHandle,
    db: &UniDtkDatabase,
    id: &str,
    enabled: bool,
) -> Result<(), String> {
    let _switch = MODULE_SWITCH
        .lock()
        .map_err(|_| "module switch lock poisoned".to_string())?;
    let registry = app.registry().ok_or("modules are not started yet")?;
    let module = registry
        .get(id)
        .ok_or_else(|| format!("unknown module: {id}"))?;
    let mut disabled = db.get_disabled_modules_or_reset(|why| {
        log_line(format!("module {id}: disabled list damaged ({why})"));
    })?;
    if enabled {
        module.resume(module_context(app, module, true))?;
    } else {
        module.suspend()?;
    }
    disabled.retain(|m| m != id);
    if !enabled {
        disabled.push(id.to_string());
    }
    db.set_disabled_modules(&disabled)?;
    log_line(format!("module {id}: {}", if enabled { "on" } else { "off" }));
    Ok(())
}

#[cfg(target_os = "android")]
pub(crate) fn pick_shortcut_target_with(
    _app: &KernelHandle,
    _folder: bool,
) -> Result<Option<start_menu::ShortcutDraft>, String> {
    Ok(None)
}

#[cfg(target_os = "android")]
#[derive(serde::Serialize)]
pub(crate) struct ClipboardShortcuts {
    files: Vec<String>,
    text: Option<String>,
}

#[cfg(target_os = "android")]
pub(crate) fn clipboard_shortcuts() -> Result<ClipboardShortcuts, String> {
    let text = unidtk_api::android_bridge::platform()
        .map(|b| b.get_clipboard_text())
        .filter(|s| !s.is_empty());
    Ok(ClipboardShortcuts {
        files: Vec::new(),
        text,
    })
}

#[cfg(target_os = "android")]
pub(crate) fn quit_with(_app: &KernelHandle) {}

#[cfg(target_os = "android")]
pub(crate) fn open_explorer_at(
    _app: &KernelHandle,
    _db: &UniDtkDatabase,
    path: Option<String>,
) {
    let target = path.unwrap_or_else(|| "/storage/emulated/0".into());
    unidtk_api::emit("explorer-open", json!(target));
}

#[cfg(target_os = "android")]
pub(crate) fn open_path_at(_app: &KernelHandle, target: String) -> Result<(), String> {
    if target.is_empty() || target.chars().any(|c| c.is_control()) {
        return Err("empty or malformed target".into());
    }
    start_menu::launch(&target, "")
}

#[cfg(target_os = "android")]
static WIDGETS: &[&unidtk_shell::widget::WidgetType] = &[
    &unidtk_native_clock::WIDGET,
    &unidtk_native_glyph_bar::WIDGET,
    &unidtk_native_vpn::WIDGET,
    &unidtk_native_mp3_player::WIDGET,
    &unidtk_native_micrographics::WIDGET,
    &unidtk_native_telegram::WIDGET,
    &unidtk_native_explorer::WIDGET,
];

#[cfg(target_os = "android")]
static KERNEL_BOOTED: OnceLock<()> = OnceLock::new();

#[cfg(target_os = "android")]
fn boot_inprocess_kernel() {
    if KERNEL_BOOTED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("unidtk-android-kernel".into())
        .spawn(|| {
            unidtk_api::set_logger(|message| log_line(message));
            let _ = logging::init_early_file(unidtk_api::paths::logs_dir().join("unidtk.log"));
            log_line("android kernel: boot start");

            let app = KernelHandle::new();

            let registry = match registry::Registry::new(
                registry::all_modules()
                    .into_iter()
                    .map(Arc::from)
                    .collect(),
            ) {
                Ok(r) => Arc::new(r),
                Err(err) => {
                    log_line(format!("android kernel: registry init failed: {err}"));
                    return;
                }
            };
            let mut state_events = registry.state_events();
            state_events.push(desk_layout::EVENT);
            state_events.push(updater::EVENT);
            let _ = events::declare_state_events(state_events);
            app.set_registry(registry.clone());

            unidtk_api::set_emitter(|event, payload| {
                events::publish(event, payload);
            });

            let db_path = UniDtkDatabase::default_path();
            match UniDtkDatabase::open(&db_path).map(Arc::new) {
                Ok(db) => {
                    app.set_db(db.clone());
                    log_line(format!(
                        "android kernel: redb ready ({})",
                        db_path.display()
                    ));
                }
                Err(err) => {
                    log_line(format!("android kernel: redb open failed: {err}"));
                    return;
                }
            }

            let logs_app = app.clone();
            let _ = std::thread::Builder::new()
                .name("unidtk-logs-open".into())
                .spawn(move || {
                    if let Ok(store) = LogStore::open(LogStore::default_path()).map(Arc::new) {
                        logging::init(
                            store.clone(),
                            Some(unidtk_api::paths::logs_dir().join("unidtk.log")),
                        );
                        logs_app.set_logs(store);
                        log_line("android kernel: log store ready");
                    }
                });

            let disabled: std::collections::HashSet<String> = app
                .db()
                .and_then(|db| db.get_disabled_modules().ok())
                .unwrap_or_default()
                .into_iter()
                .collect();

            for module in registry.in_start_order() {
                let id = module.id();
                if let Err(err) =
                    module.init(module_context(&app, module, !disabled.contains(id)))
                {
                    log_line(format!("android kernel: module {id} failed: {err}"));
                } else {
                    log_line(format!("android kernel: module {id} started"));
                }
            }

            let Some(db_arc) = app.db() else { return };
            let server = Arc::new(ipc::IpcServer::new(db_arc, app.clone()));

            let dispatch_srv = server.clone();
            let dispatch: Arc<unidtk_shell::KernelDispatchFn> =
                Arc::new(move |cmd: &str, args: Value| {
                    if cmd == "android_pick_wallpaper" {
                        let ok = unidtk_api::android_bridge::platform()
                            .map(|b| b.pick_custom_wallpaper())
                            .unwrap_or(false);
                        return Ok(json!({ "ok": ok }));
                    }
                    if cmd == "android_clear_wallpaper" {
                        let ok = unidtk_api::android_bridge::platform()
                            .map(|b| b.clear_custom_wallpaper())
                            .unwrap_or(false);
                        return Ok(json!({ "ok": ok }));
                    }
                    let req = json!({ "cmd": cmd, "args": args });
                    dispatch_srv.dispatch(&req, unidtk_api::commands::Door::Ui)
                });

            let sub_slot: Arc<Mutex<Option<(Arc<events::Subscription>, Arc<std::sync::atomic::AtomicBool>)>>> =
                Arc::new(Mutex::new(None));
            let sub_slot_subscribe = sub_slot.clone();
            let subscribe: Arc<unidtk_shell::KernelSubscribeFn> =
                Arc::new(move |topics: &[&'static str], cb: unidtk_shell::EventCallbackFn| {
                    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let wake_pair = Arc::new((Mutex::new(false), Condvar::new()));
                    let wake_tx = wake_pair.clone();
                    let sub = Arc::new(events::subscribe_with_wake(Arc::new(move || {
                        if let Ok(mut g) = wake_tx.0.lock() {
                            *g = true;
                            wake_tx.1.notify_all();
                        }
                    })));
                    for topic in topics {
                        if let Ok(init) = sub.subscribe_topic(topic, None) {
                            if let events::SubscribeInit::Snapshot(Some(frame)) = init {
                                cb(frame.event, frame.seq, frame.payload, true);
                            }
                        }
                    }
                    if let Ok(mut slot) = sub_slot_subscribe.lock() {
                        if let Some((_, prev_stop)) = slot.replace((sub.clone(), stop_flag.clone())) {
                            prev_stop.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    let loop_stop = stop_flag;
                    let _ = std::thread::Builder::new()
                        .name("unidtk-inproc-events".into())
                        .spawn(move || {
                            while !loop_stop.load(std::sync::atomic::Ordering::Acquire) {
                                let items = sub.drain();
                                if items.is_empty() {
                                    let mut g = wake_pair
                                        .0
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    while !*g && !loop_stop.load(std::sync::atomic::Ordering::Acquire) {
                                        let (next, _) = wake_pair
                                            .1
                                            .wait_timeout(g, Duration::from_secs(1))
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        g = next;
                                    }
                                    *g = false;
                                    continue;
                                }
                                for item in items {
                                    if let events::Delivery::Frame(frame) = item {
                                        cb(frame.event, frame.seq, frame.payload, false);
                                    }
                                }
                            }
                        });
                });

            let sub_slot_interest = sub_slot;
            let set_interest: Arc<unidtk_shell::KernelSubToggleFn> =
                Arc::new(move |event: &str, active: bool| {
                    if let Ok(guard) = sub_slot_interest.lock() {
                        if let Some((sub, _)) = guard.as_ref() {
                            if active {
                                let _ = sub.subscribe_topic(event, None);
                            } else {
                                sub.unsubscribe_topic(event);
                            }
                        }
                    }
                });

            unidtk_shell::install_inprocess_kernel(dispatch, subscribe, set_interest);
            log_line("android kernel: ready");
        })
        .ok();
}

#[cfg(target_os = "android")]
pub fn android_entry() {
    boot_inprocess_kernel();
    unidtk_shell::run_android(
        include_str!(concat!(env!("OUT_DIR"), "/modules.json")),
        WIDGETS,
    );
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(
    vm: *mut std::ffi::c_void,
    _reserved: *mut std::ffi::c_void,
) -> i32 {
    android_bridge::init_from_jni_on_load(vm);
    rune::__android::jni_on_load(vm, android_entry)
}

#[cfg(test)]
mod log_line_tests {
    use super::split_log_line;

    #[test]
    fn a_short_line_travels_as_one_piece() {
        assert_eq!(split_log_line("android kernel: ready", 3_500), vec!["android kernel: ready"]);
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
