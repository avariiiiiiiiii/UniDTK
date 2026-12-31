//! Android in-process kernel boot, `logcat` bridge, and platform shims.
//!
//! Keeps `unidtk-kernel` strictly decoupled from `unidtk-shell` and native widgets:
//! [`boot_android`] starts the in-process kernel on a background thread and passes
//! the three pure-Rust dispatch/subscription closures back to `core/desktop/android_main.rs`.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::log_store::LogStore;
use crate::platform::android::jni_bridge;
use crate::unidtk_db::UniDtkDatabase;
use crate::{
    desk_layout, events, ipc, logging, module_context, module_table, registry, split_log_line,
    start_menu, KernelHandle,
};

pub type AndroidKernelDispatchFn = dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync;
pub type AndroidEventCallbackFn = Box<dyn Fn(String, u64, Value, bool) + Send + Sync>;
pub type AndroidKernelSubscribeFn =
    dyn Fn(&[&'static str], AndroidEventCallbackFn) + Send + Sync;
pub type AndroidKernelSubToggleFn = dyn Fn(&str, bool) + Send + Sync;

pub struct AndroidKernelHooks {
    pub dispatch: Arc<AndroidKernelDispatchFn>,
    pub subscribe: Arc<AndroidKernelSubscribeFn>,
    pub set_interest: Arc<AndroidKernelSubToggleFn>,
}

/// One log record: the file the kernel keeps, and the same line in `logcat`.
pub(crate) fn log_line(message: impl AsRef<str>) {
    let msg = message.as_ref();
    logging::log_backend("unidtk", msg);
    logcat(msg);
}

/// The `logcat` half of [`log_line`], tagged `UniDTK` (the tag `udtk logs -android` filters on).
fn logcat(message: &str) {
    const ANDROID_LOG_INFO: std::ffi::c_int = 4;
    const CHUNK: usize = 3_500;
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
            rune_core::android_ffi::__android_log_write(
                ANDROID_LOG_INFO,
                tag.as_ptr(),
                line.as_ptr(),
            );
        }
    }
}

pub(crate) fn is_shutting_down() -> bool {
    false
}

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

pub(crate) mod hotkeys {
    pub fn set_native_input_focus(_focused: bool) -> Result<(), String> {
        Ok(())
    }
}

pub(crate) mod weather_location {
    use crate::KernelHandle;
    pub fn request(_app: KernelHandle) -> Result<serde_json::Value, String> {
        Ok(serde_json::json!({ "granted": true, "platform": "android" }))
    }
}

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

pub(crate) fn pick_shortcut_target_with(
    _app: &KernelHandle,
    _folder: bool,
) -> Result<Option<start_menu::ShortcutDraft>, String> {
    Ok(None)
}

#[derive(serde::Serialize)]
pub(crate) struct ClipboardShortcuts {
    files: Vec<String>,
    text: Option<String>,
}

pub(crate) fn clipboard_shortcuts() -> Result<ClipboardShortcuts, String> {
    let text = unidtk_api::android_bridge::platform()
        .map(|b| b.get_clipboard_text())
        .filter(|s| !s.is_empty());
    Ok(ClipboardShortcuts {
        files: Vec::new(),
        text,
    })
}

pub(crate) fn quit_with(_app: &KernelHandle) {}

pub(crate) fn open_explorer_at(
    _app: &KernelHandle,
    _db: &UniDtkDatabase,
    path: Option<String>,
) {
    let target = path.unwrap_or_else(|| "/storage/emulated/0".into());
    unidtk_api::emit("explorer-open", json!(target));
}

pub(crate) fn open_path_at(_app: &KernelHandle, target: String) -> Result<(), String> {
    if target.is_empty() || target.chars().any(|c| c.is_control()) {
        return Err("empty or malformed target".into());
    }
    start_menu::launch(&target, "")
}

/// Initializes JNI `GlobalRef` handles on ART's app-classloader thread inside `JNI_OnLoad`.
///
/// # Safety
/// `vm` must be the valid `JavaVM*` passed to `JNI_OnLoad` on the ART loader thread.
pub unsafe fn init_jni(vm: *mut std::ffi::c_void) {
    unsafe { jni_bridge::init_from_jni_on_load(vm) };
}

static KERNEL_BOOTED: OnceLock<()> = OnceLock::new();

/// Starts the single-process Android kernel once on a background thread and invokes
/// `on_ready` with the in-process command dispatch and event-broker closures.
pub fn boot_android<F>(table: &'static str, on_ready: F)
where
    F: FnOnce(AndroidKernelHooks) + Send + 'static,
{
    module_table::install(table);
    if KERNEL_BOOTED.set(()).is_err() {
        return;
    }
    std::thread::Builder::new()
        .name("unidtk-android-kernel".into())
        .spawn(move || {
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
                    log_line(format!("android kernel: redb ready ({})", db_path.display()));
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
            let dispatch: Arc<AndroidKernelDispatchFn> =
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

            let sub_slot: Arc<
                Mutex<Option<(Arc<events::Subscription>, Arc<std::sync::atomic::AtomicBool>)>>,
            > = Arc::new(Mutex::new(None));
            let sub_slot_subscribe = sub_slot.clone();
            let subscribe: Arc<AndroidKernelSubscribeFn> =
                Arc::new(move |topics: &[&'static str], cb: AndroidEventCallbackFn| {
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
                        if let Some((_, prev_stop)) =
                            slot.replace((sub.clone(), stop_flag.clone()))
                        {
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
                                    while !*g
                                        && !loop_stop.load(std::sync::atomic::Ordering::Acquire)
                                    {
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
            let set_interest: Arc<AndroidKernelSubToggleFn> =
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

            on_ready(AndroidKernelHooks {
                dispatch,
                subscribe,
                set_interest,
            });
            log_line("android kernel: ready");
        })
        .ok();
}
