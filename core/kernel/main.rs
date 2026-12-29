#![windows_subsystem = "windows"]

mod kernel_app;
mod weather_location;
mod network;

// Every module lives behind the `unidtk-api` contract as a real crate: the
// kernel depends on them as Cargo packages instead of including their sources.
use unidtk_mod_explorer as explorer;
use unidtk_mod_micrographics as micrographics;

mod hotkeys;
mod input;
mod layout;
mod touchpad;
mod ipc;
mod library_migration;
mod explorer_migration;
mod log_store;
mod logging;
mod module_db;
mod module_settings;
mod module_store;
mod panic_hook;
pub mod registry;
mod cli_bridge;
mod command_inventory;
mod desk_layout;
mod module_table;
mod events;
mod host_supervisor;
mod ws;
mod unidtk_db;
mod shell_db;
mod shutdown;
mod start_menu;
mod ota_manifest;
mod updater;

pub use kernel_app::KernelHandle;

use crate::log_store::LogStore;
use crate::unidtk_db::UniDtkDatabase;

use std::{
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};

const WARM_DATA_OPEN_THRESHOLD_MS: u64 = 150;
const COLD_LOGS_OPEN_FALLBACK: Duration = Duration::from_secs(5);

pub(crate) fn log_line(message: impl AsRef<str>) {
    crate::logging::log_backend("unidtk", message);
}

fn should_defer_logs_open(data_open_ms: u64) -> bool {
    data_open_ms >= WARM_DATA_OPEN_THRESHOLD_MS
}

struct DataOpenSignal {
    elapsed_ms: Mutex<Option<u64>>,
    cv: std::sync::Condvar,
}

impl DataOpenSignal {
    fn new() -> Self {
        Self {
            elapsed_ms: Mutex::new(None),
            cv: std::sync::Condvar::new(),
        }
    }

    fn complete(&self, ms: u64) {
        let mut guard = self
            .elapsed_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(ms);
            self.cv.notify_all();
        }
    }

    fn wait(&self) -> u64 {
        let mut guard = self
            .elapsed_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while guard.is_none() && !is_shutting_down() {
            let (next, _) = self
                .cv
                .wait_timeout(guard, Duration::from_millis(250))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
        guard.unwrap_or(u64::MAX)
    }
}

/// Native Rune is the sole desktop host.
pub(crate) fn is_native_host() -> bool {
    true
}

/// Single idempotent shutdown path shared by every exit route (tray quit,
/// `quit_app` command, Windows session end).
static SHUTDOWN: ShutdownLatch = ShutdownLatch::new();

const SECOND_SHUTDOWN_BUDGET: Duration = Duration::from_secs(10);
const VPN_STOP_BUDGET: Duration = Duration::from_secs(2);

struct ShutdownLatch {
    started: std::sync::atomic::AtomicBool,
    done: Mutex<bool>,
    finished: std::sync::Condvar,
}

impl ShutdownLatch {
    const fn new() -> Self {
        Self {
            started: std::sync::atomic::AtomicBool::new(false),
            done: Mutex::new(false),
            finished: std::sync::Condvar::new(),
        }
    }

    fn begin(&self) -> bool {
        !self.started.swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    fn is_started(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn finish(&self) {
        let mut done = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        self.finished.notify_all();
    }

    fn wait(&self, budget: Duration) -> bool {
        let done = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (done, _) = self
            .finished
            .wait_timeout_while(done, budget, |done| !*done)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done
    }
}

/// Stop every subsystem exactly once.
///
/// Flushes and checkpoints `unidtk_logs.redb` FIRST so that even if Windows
/// forcefully terminates the process mid-`WM_ENDSESSION` while VPN stop runs,
/// the next cold boot avoids multi-second redb crash recovery.
pub(crate) fn app_shutdown(app: &KernelHandle, wait_for_vpn: bool) {
    if !SHUTDOWN.begin() {
        if wait_for_vpn && !SHUTDOWN.wait(SECOND_SHUTDOWN_BUDGET) {
            log_line("shutdown: the first exit route did not finish within the budget");
        }
        return;
    }
    log_line("shutdown: begin");
    crate::ipc::cleanup_cli_token_file();
    // Early durable checkpoint before slow/external shutdown hooks (VPN schtasks).
    crate::logging::flush();

    drop(if wait_for_vpn {
        MODULE_SWITCH.lock().ok()
    } else {
        MODULE_SWITCH.try_lock().ok()
    });

    let budget = if wait_for_vpn {
        VPN_STOP_BUDGET
    } else {
        Duration::ZERO
    };
    if let Some(registry) = app.registry() {
        for (id, error) in registry.shutdown(budget) {
            log_line(format!("shutdown: module {id}: {error}"));
        }
    }
    hotkeys::shutdown();
    host_supervisor::shutdown(wait_for_vpn);
    // Final drain for shutdown log lines.
    log_line("shutdown: done");
    crate::logging::flush();
    SHUTDOWN.finish();
}

pub(crate) fn is_shutting_down() -> bool {
    SHUTDOWN.is_started()
}

fn module_context(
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

fn disabled_module_set(app: &KernelHandle) -> std::collections::HashSet<String> {
    match app.db() {
        Some(db) => db
            .get_disabled_modules_or_reset(|why| {
                log_line(format!(
                    "setup: disabled_modules is damaged ({why}); every module starts enabled"
                ));
            })
            .unwrap_or_else(|error| {
                log_line(format!(
                    "setup: disabled_modules cannot be read ({error}); every module starts enabled"
                ));
                Vec::new()
            })
            .into_iter()
            .collect(),
        None => std::collections::HashSet::new(),
    }
}

fn store_factory() -> Arc<dyn unidtk_api::StoreFactory> {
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

pub(crate) fn pick_shortcut_target_with(
    _app: &KernelHandle,
    folder: bool,
) -> Result<Option<start_menu::ShortcutDraft>, String> {
    let Some(path) = kernel_app::pick_file_or_folder(folder)? else {
        return Ok(None);
    };
    start_menu::describe(path.display().to_string()).map(Some)
}

#[derive(serde::Serialize)]
pub(crate) struct ClipboardShortcuts {
    files: Vec<String>,
    text: Option<String>,
}

pub(crate) fn clipboard_shortcuts() -> Result<ClipboardShortcuts, String> {
    let files: Vec<String> = explorer::clipboard::paste_files_from_clipboard()?
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    let text = if files.is_empty() {
        explorer::clipboard::paste_text_from_clipboard()?
    } else {
        None
    };
    Ok(ClipboardShortcuts { files, text })
}

pub(crate) fn quit_with(app: &KernelHandle) {
    app_shutdown(app, true);
    app.exit(0);
}

static MODULE_SWITCH: Mutex<()> = Mutex::new(());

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
    disabled.retain(|m| m != id);
    if !enabled {
        disabled.push(id.to_string());
    }
    db.set_disabled_modules(&disabled)?;
    log_line(format!("module {id}: {}", if enabled { "on" } else { "off" }));
    Ok(())
}

pub(crate) fn open_explorer_at(_app: &KernelHandle, db: &UniDtkDatabase, path: Option<String>) {
    let target_path = path.unwrap_or_default();
    let explorer_disabled = db
        .get_disabled_modules()
        .map(|list| list.iter().any(|id| id == "explorer"))
        .unwrap_or(false);
    if explorer_disabled {
        log_line(format!("open_explorer: module disabled, falling back to OS explorer for {target_path}"));
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("explorer.exe");
            if !target_path.is_empty() {
                if std::path::Path::new(&target_path).is_file() {
                    let mut arg = std::ffi::OsString::from("/select,");
                    arg.push(&target_path);
                    cmd.arg(arg);
                } else {
                    cmd.arg(&target_path);
                }
            }
            let _ = cmd.spawn();
        }
        return;
    }
    log_line(format!("open_explorer: path={target_path}"));
    unidtk_api::emit("explorer-open", serde_json::json!(target_path));
}

/// Opens a downloaded file or a link the widget asks for. A URI is allowed only for the schemes
/// the app trusts, and `tg:` is handed to the Telegram widget instead of the system handler; a
/// local target must be an absolute path. Nothing here takes a raw message-derived string to
/// `ShellExecuteW` without the scheme check.
pub(crate) fn open_path_at(_app: &KernelHandle, target: String) -> Result<(), String> {
    if target.is_empty() || target.chars().any(|c| c.is_control()) {
        return Err("empty or malformed target".into());
    }
    if let Some((scheme, _)) = target.split_once(':') {
        let scheme_ok = !scheme.is_empty()
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if scheme_ok {
            let scheme = scheme.to_ascii_lowercase();
            if !matches!(scheme.as_str(), "http" | "https" | "mailto" | "tg") {
                return Err(format!("the {scheme}: scheme is not allowed"));
            }
            if target.chars().any(|c| c.is_whitespace()) {
                return Err("a link cannot contain whitespace".into());
            }
            if scheme == "tg" {
                unidtk_api::emit("telegram-open-uri", serde_json::json!(target));
                return Ok(());
            }
            return start_menu::launch(&target, "");
        }
    }
    if !std::path::Path::new(&target).is_absolute() {
        return Err("a local target must be an absolute path".into());
    }
    start_menu::launch(&target, "")
}

static DISPLAY_CHANGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn trigger_display_change() {
    let seq = DISPLAY_CHANGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        if DISPLAY_CHANGE_SEQ.load(std::sync::atomic::Ordering::SeqCst) != seq {
            return;
        }
        host_supervisor::notify_display_changed();
        unidtk_api::emit("display-changed", serde_json::Value::Null);
    });
}

/// Resolves a repository `.env` strictly for a developer checkout binary
/// (`<repo>/target/<profile>/unidtk.exe` where `<repo>/toolchain/Cargo.toml`
/// exists). An installed copy under `C:\Program Files\UniDTK` must never walk
/// parent directories (`C:\Program Files\`, `C:\`, etc.) to pick up stray `.env`
/// files (#385).
fn dev_checkout_env_path(exe_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let profile_dir = exe_path.parent()?;
    let target_dir = profile_dir.parent()?;
    if !target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("target"))
    {
        return None;
    }
    let repo_root = target_dir.parent()?;
    if !repo_root.join("toolchain").join("Cargo.toml").is_file() {
        return None;
    }
    let candidate = repo_root.join(".env");
    candidate.is_file().then_some(candidate)
}

fn load_env_into_process() {
    let Some(exe) = std::env::current_exe().ok() else {
        return;
    };
    let Some(candidate) = dev_checkout_env_path(&exe) else {
        return;
    };
    if let Ok(text) = std::fs::read_to_string(&candidate) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').to_string();
                if !k.is_empty() && std::env::var(k).is_err() {
                    std::env::set_var(k, v);
                }
            }
        }
    }
}

#[cfg(test)]
mod shutdown_latch_tests {
    use super::ShutdownLatch;
    use std::time::{Duration, Instant};

    #[test]
    fn a_second_exit_route_waits_for_the_first() {
        static LATCH: ShutdownLatch = ShutdownLatch::new();
        assert!(LATCH.begin(), "the first caller runs the shutdown");
        assert!(!LATCH.begin(), "only once");
        let first = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            LATCH.finish();
        });
        let started = Instant::now();
        assert!(
            LATCH.wait(Duration::from_secs(5)),
            "the second caller saw the end"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "returned before the first finished"
        );
        first.join().unwrap();
    }

    #[test]
    fn the_wait_is_bounded() {
        static LATCH: ShutdownLatch = ShutdownLatch::new();
        assert!(LATCH.begin());
        assert!(
            !LATCH.wait(Duration::from_millis(50)),
            "a stuck first caller does not hold the second forever"
        );
    }

    #[test]
    fn logs_open_defers_only_on_cold_data_open() {
        assert!(!super::should_defer_logs_open(17));
        assert!(!super::should_defer_logs_open(149));
        assert!(super::should_defer_logs_open(150));
        assert!(super::should_defer_logs_open(6056));

        let signal = std::sync::Arc::new(super::DataOpenSignal::new());
        let tx = signal.clone();
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            tx.complete(42);
            tx.complete(999);
        });
        assert_eq!(signal.wait(), 42);
        setter.join().unwrap();
    }

    #[test]
    fn dotenv_lookup_only_accepts_dev_checkout_never_installed_parents() {
        let root = std::env::temp_dir().join(format!("unidtk-dotenv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let installed_dir = root.join("Program Files").join("UniDTK");
        std::fs::create_dir_all(&installed_dir).unwrap();
        std::fs::write(root.join(".env"), "SECRET=bad\n").unwrap();
        std::fs::write(root.join("Program Files").join(".env"), "SECRET=bad2\n").unwrap();
        assert_eq!(
            super::dev_checkout_env_path(&installed_dir.join("unidtk.exe")),
            None,
            "installed executable must never walk parent folders for .env"
        );

        let repo = root.join("repo");
        let target_release = repo.join("target").join("release");
        std::fs::create_dir_all(&target_release).unwrap();
        std::fs::create_dir_all(repo.join("toolchain")).unwrap();
        std::fs::write(repo.join("toolchain").join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(repo.join(".env"), "DEV_ONLY=1\n").unwrap();
        assert_eq!(
            super::dev_checkout_env_path(&target_release.join("unidtk.exe")),
            Some(repo.join(".env"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

fn main() {
    panic_hook::install_panic_hook();
    unidtk_api::set_logger(|message| log_line(message));
    load_env_into_process();

    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_bridge::try_handle_cli_flag(&args) {
        std::process::exit(code);
    }
    let _single_instance = match kernel_app::acquire_single_instance(&args) {
        Ok(Some(guard)) => guard,
        Ok(None) => return,
        Err(err) => {
            crate::logging::ensure_file(unidtk_api::paths::logs_dir().join("unidtk.log"));
            log_line(format!("startup: single-instance mutex failed: {err}"));
            return;
        }
    };

    // Rotate `unidtk.log` once before opening it (and only in the single primary
    // instance so a secondary forwarder never races the running process).
    let log_rotated =
        crate::logging::init_early_file(unidtk_api::paths::logs_dir().join("unidtk.log"));
    log_line("main: start");
    if log_rotated {
        log_line("startup: rotated unidtk.log -> unidtk.log.1 (> 5 MiB)");
    }
    let startup_started = std::time::Instant::now();

    // Launch the native Rune desktop host immediately on a background thread
    // (t = 0 ms) so process load, DX12 init, and window creation overlap fully
    // with database open, module init, and WS bind.
    host_supervisor::prewarm_host_async();

    let app = KernelHandle::new();
    let data_signal = Arc::new(DataOpenSignal::new());

    // Open data store in background while registry/tray/session-end initialize.
    let data_signal_tx = data_signal.clone();
    let data_bootstrap = thread::spawn(move || {
        let started = std::time::Instant::now();
        let path = UniDtkDatabase::default_path();
        match library_migration::backup_before_migration(&path) {
            Ok(Some(backup)) => log_line(format!("startup: library backup {}", backup.display())),
            Ok(None) => {}
            Err(error) => log_line(format!("startup: library backup failed: {error}")),
        }
        let result = UniDtkDatabase::open(&path).map(Arc::new);
        if let Ok(db) = &result {
            match library_migration::migrate_if_needed(&db.raw_db()) {
                Ok(Some(report)) => {
                    log_line(format!(
                        "library: migrated {} tracks / {} playlists / {} links into mods/mp3_player",
                        report.tracks, report.playlists, report.links
                    ));
                }
                Ok(None) => {}
                Err(error) => log_line(format!("library: migration failed: {error}")),
            }
            match explorer_migration::migrate_if_needed(&db.raw_db()) {
                Ok(true) => {
                    log_line("explorer: migrated legacy tabs/sort into mods/explorer");
                }
                Ok(false) => {}
                Err(error) => log_line(format!("explorer: tabs migration failed: {error}")),
            }
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        log_line(format!("startup: data open {} ms", elapsed_ms));
        data_signal_tx.complete(if result.is_ok() { elapsed_ms } else { 0 });
        result
    });

    // Open log store off the cold-boot critical path: wait for `unidtk.redb` open
    // first, and on cold boots (>= 150 ms data open) defer until the native desktop
    // host reports ready or the fallback timeout expires.
    let logs_app = app.clone();
    let logs_data_signal = data_signal.clone();
    thread::Builder::new()
        .name("unidtk-logs-open".into())
        .spawn(move || {
            let data_open_ms = logs_data_signal.wait();
            if is_shutting_down() {
                crate::logging::discard_pre_init();
                return;
            }
            if should_defer_logs_open(data_open_ms) {
                let _ = host_supervisor::wait_until_ready(COLD_LOGS_OPEN_FALLBACK);
            }
            if is_shutting_down() {
                crate::logging::discard_pre_init();
                return;
            }
            let started = std::time::Instant::now();
            match LogStore::open(LogStore::default_path()).map(Arc::new) {
                Ok(store) => {
                    crate::logging::init(
                        store.clone(),
                        Some(unidtk_api::paths::logs_dir().join("unidtk.log")),
                    );
                    logs_app.set_logs(store);
                    log_line(format!(
                        "startup: logs open {} ms",
                        started.elapsed().as_millis()
                    ));
                    log_line("setup: log store ready (unidtk_logs.redb)");
                }
                Err(error) => {
                    crate::logging::discard_pre_init();
                    log_line(format!("setup: log redb open failed (file log only): {error}"));
                }
            }
        })
        .expect("spawn logs open thread");

    let registry = match registry::Registry::new(
        registry::all_modules()
            .into_iter()
            .map(Arc::from)
            .collect(),
    ) {
        Ok(r) => Arc::new(r),
        Err(err) => {
            log_line(format!("startup: registry init failed: {err}"));
            return;
        }
    };
    let mut state_events = registry.state_events();
    state_events.push(desk_layout::EVENT);
    state_events.push(updater::EVENT);
    if let Err(err) = events::declare_state_events(state_events) {
        log_line(format!("startup: state events init failed: {err}"));
        return;
    }
    hotkeys::register_module_hotkeys(
        registry
            .in_start_order()
            .iter()
            .flat_map(|module| module.hotkeys()),
    );
    app.set_registry(registry.clone());

    unidtk_api::set_emitter(|event, payload| {
        events::publish(event, payload);
    });
    network::install();

    if let Err(err) = kernel_app::init_window_and_tray(&app) {
        log_line(format!("startup: kernel window/tray init failed: {err}"));
        return;
    }
    shutdown::install(app.clone());

    // Await data store before initializing modules and serving WS/IPC.
    {
        let db_path = UniDtkDatabase::default_path();
        let data_res = data_bootstrap
            .join()
            .unwrap_or_else(|_| Err("data bootstrap panicked".into()));
        data_signal.complete(0);
        match data_res {
            Ok(arc) => {
                let folders_to_migrate = unidtk_api::paths::data_dir().join("folders");
                if let Ok(migrated) = arc.auto_migrate_disk_folders(&folders_to_migrate) {
                    if migrated > 0 {
                        log_line(format!(
                            "setup: auto-migrated {migrated} folders from disk to redb"
                        ));
                    }
                }
                let shortcuts_db = arc.clone();
                thread::spawn(move || {
                    match start_menu::migrate_copied_shortcuts(&shortcuts_db) {
                        Ok(0) => {}
                        Ok(n) => log_line(format!(
                            "setup: {n} folder shortcuts now point at their real targets"
                        )),
                        Err(e) => log_line(format!("setup: shortcut copy migration failed: {e}")),
                    }
                    match start_menu::repair_msi_shortcuts(&shortcuts_db) {
                        Ok(0) => {}
                        Ok(n) => log_line(format!(
                            "setup: repaired {n} MSI advertised folder shortcuts"
                        )),
                        Err(e) => log_line(format!("setup: MSI shortcut repair failed: {e}")),
                    }
                });
                app.set_db(arc.clone());
                updater::init_from_db(&arc);
                log_line(format!(
                    "setup: redb data store ready ({})",
                    db_path.display()
                ));
            }
            Err(error) => {
                log_line(format!("setup: redb open failed (file log only): {error}"));
            }
        }
    }

    log_line("setup: desk_host=native");
    let disabled_mods = disabled_module_set(&app);

    for module in registry.in_start_order() {
        let id = module.id();
        if let Err(err) = module.init(module_context(&app, module, !disabled_mods.contains(id))) {
            log_line(format!("setup: module {id} failed: {err}"));
        } else {
            log_line(format!("setup: module {id} started"));
        }
    }

    if let Some(db_arc) = app.db() {
        let server = ipc::IpcServer::new(db_arc, app.clone());
        match ws::start(server.clone(), ws::new_token()) {
            Some(port) => log_line(format!("setup: ui ws door on 127.0.0.1:{port}")),
            None => log_line("setup: ui ws door unavailable (app keeps running)"),
        }
        server.start();
    } else {
        log_line("setup: ipc server skipped (no redb)");
    }

    if let Some(path) = explorer::window::parse_open_arg(&args) {
        log_line(format!("setup: explorer launch arg={path:?}"));
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(800));
            unidtk_api::emit("explorer-open", serde_json::json!(path));
        });
    }

    thread::spawn(|| {
        match explorer::registry::install_as_default_file_manager() {
            Ok(()) => log_line("setup: registry overlay installed"),
            Err(e) => log_line(format!("setup: registry overlay failed: {e}")),
        }
    });

    hotkeys::init();
    input::start_native_listeners();

    if let Err(err) = host_supervisor::start_host(ws::port(), ws::token()) {
        log_line(format!("setup: native host start failed: {err}"));
    }

    updater::start_background_checker(app.clone());

    log_line("setup: done");
    log_line(format!(
        "startup: setup complete at {} ms",
        startup_started.elapsed().as_millis()
    ));

    kernel_app::run_message_loop();
}
