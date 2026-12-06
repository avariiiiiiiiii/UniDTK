//! Shared Tauri command surface for every shell that embeds the music core
//! (neuro-music desktop app, app-tauri wallpaper app, future shells).
//!
//! All hot-path commands are `async` and wrap blocking work in
//! `unidtk_api::async_runtime::spawn_blocking` so the IPC thread is never held.
//! Each binary's `main.rs` just builds the state and lists these names in
//! `tauri::generate_handler!`.

use std::sync::{Arc, Mutex};

use crate::{
    library::config::{AppConfig, ConfigStore},
    library::db::{Database, Playlist, Track},
    playback::player::{PlayerManager, PlayerState},
    sync::sync::{
        spawn_auto_playlist_sync, spawn_auto_update, update_yt_dlp, SyncManager, SyncTask,
    },
};

#[derive(Clone)]
pub struct AppState {
    pub config: ConfigStore,
    pub db: Database,
    pub player: PlayerManager,
    pub sync: SyncManager,
    /// Spectrum capture (visualizer): the submodule owns it itself; the kernel
    /// no longer starts or stops it.
    audio: Arc<Mutex<Option<crate::audio::AudioState>>>,
}

/// mpv IPC pipe of the wallpaper shell: the name belongs to the module; the kernel does not know it.
const MPV_PIPE: &str = r"\\.\pipe\mpv-wallpaper";

impl AppState {
    /// Build the full state graph (config → library → player/sync/spectrum) from
    /// the context the kernel hands over. The library lives in the module's own
    /// key slice of `unidtk.redb`; the raw engine never reaches this module.
    pub fn bootstrap(ctx: unidtk_api::ModuleContext) -> Result<Self, String> {
        // The module publishes events through the contract (`unidtk_api::emit`), so it
        // no longer needs its own `AppHandle` at all.
        let config = ConfigStore::load().map_err(|e| e.to_string())?;
        // AI DJ keeps its embeddings in a separate file: its own write queue (redb allows
        // one writer per file), its own commit durability, and the ability to delete
        // the whole file. The kernel chooses the path — see `core/kernel/module_store.rs`.
        let ai_dj_store = ctx.store(
            unidtk_api::StoreSpec::cache("ai_dj")
                .legacy(&["unidtk_ai_dj.redb"])
                // The previous AI DJ layout used two tables; the contract provides flat keys.
                .legacy_tables(&[("embeddings", "emb:"), ("analyses", "ana:")]),
        )?;
        crate::ai::ai_dj::set_store(ai_dj_store);
        let db = Database::new(ctx.into_db());
        if let Err(error) = db.recover_pending_recordings() {
            unidtk_api::log(format!("mp3-player: recording recovery failed: {error}"));
        }
        // Covers from `<id>.jpg` next to the tracks are repaired once at library start.
        if let Err(error) = db.repair_missing_thumbnails() {
            unidtk_api::log(format!("mp3-player: thumbnail repair failed: {error}"));
        }
        // Observability: one log line with the real library size; the maintenance
        // session uses it to verify the migration on the live database.
        let tracks = db.list_tracks(None).map(|tracks| tracks.len()).unwrap_or(0);
        let playlists = db
            .list_playlists()
            .map(|playlists| playlists.len())
            .unwrap_or(0);
        unidtk_api::log(format!(
            "mp3-player: library ready ({tracks} tracks / {playlists} playlists)"
        ));
        let player =
            PlayerManager::with_pipe_name(config.clone(), db.clone(), MPV_PIPE.to_string());
        // Crossfade is an AI DJ submodule setting: apply the saved value.
        let crossfade = config.get().ai_dj_crossfade_seconds;
        if let Err(error) = player.set_crossfade_duration(crossfade) {
            unidtk_api::log(format!("mp3-player: crossfade apply failed: {error}"));
        }
        let sync = SyncManager::new(db.clone(), config.clone());
        let state = Self {
            config,
            db,
            player,
            sync,
            audio: Arc::new(Mutex::new(None)),
        };
        Ok(state)
    }

    /// Module background jobs (auto-sync, auto-update, visualizer): started from
    /// `Mp3PlayerModule::start` once shutdown and suspend checks pass.
    pub fn start_background_jobs(&self) {
        let sync = self.sync.clone();
        let config = self.config.clone();
        unidtk_api::async_runtime::spawn(spawn_auto_playlist_sync(sync, config.clone()));
        if config.get().auto_update_enabled && !should_stop_background() {
            unidtk_api::async_runtime::spawn(spawn_auto_update(config));
        }
        if !should_stop_background() {
            let visualizer = self.config.get().visualizer_enabled;
            if let Err(error) = self.set_visualizer_enabled(visualizer) {
                unidtk_api::log(format!("mp3-player: visualizer start failed: {error}"));
            }
        }
    }

    /// Live enable/disable of spectrum capture. The outer lock guards start/stop transitions
    /// without holding the mutex while joining WASAPI threads on stop.
    fn set_visualizer_enabled(&self, enabled: bool) -> Result<(), String> {
        let stopped = {
            let mut guard = self
                .audio
                .lock()
                .map_err(|_| "visualizer lock poisoned".to_string())?;
            if IS_SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            match (enabled, guard.is_some()) {
                (true, false) => {
                    *guard = Some(crate::audio::start());
                    None
                }
                (false, true) => {
                    if let Some(audio) = guard.as_ref() {
                        audio.request_stop();
                    }
                    guard.take()
                }
                _ => None,
            }
        };
        // Join capture/FFT threads outside the mutex so concurrent toggles or status reads
        // cannot block behind WASAPI teardown.
        drop(stopped);
        Ok(())
    }

    fn visualizer_running(&self) -> bool {
        self.audio
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    /// Signal analysis, spectrum capture, live recording, and playback to stop.
    pub fn begin_shutdown(&self) {
        begin_shutdown();
        self.sync.cancel_recordings();
        if let Ok(guard) = self.audio.lock() {
            if let Some(audio) = guard.as_ref() {
                audio.detach_for_shutdown();
            }
        }
        let _ = self.player.set_pause(true);
    }
}

/// Player module: `init` starts the library and the player on a thread of
/// their own (the library load is slow and must stay off the startup path);
/// `shutdown` stops analysis, spectrum capture, and playback. The state lives
/// here, and the commands read it from here once the start is done.
pub struct Mp3PlayerModule {
    state: Arc<Mutex<Option<AppState>>>,
    /// Set while a start is under way, so a switch during it starts nothing twice.
    starting: Arc<std::sync::atomic::AtomicBool>,
}

impl Mp3PlayerModule {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(None)),
            starting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub fn state(&self) -> Option<AppState> {
        self.state.lock().expect("mp3-player module lock").clone()
    }

    fn app_state(&self) -> Result<AppState, String> {
        self.state().ok_or_else(|| "music core not ready yet".to_string())
    }

    /// Builds the state in the background and publishes it under the module lock.
    /// The exit latch and the switch are read under the same lock that `shutdown`
    /// and `suspend` take, so a player stopped or switched off during its start
    /// does not keep running.
    fn start(&self, ctx: unidtk_api::ModuleContext) {
        use std::sync::atomic::Ordering;
        if self.starting.swap(true, Ordering::SeqCst) {
            return;
        }
        let slot = self.state.clone();
        let starting = self.starting.clone();
        let spawned = std::thread::Builder::new()
            .name("mp3-player-start".into())
            .spawn(move || {
                match AppState::bootstrap(ctx) {
                    Ok(state) => {
                        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
                            state.begin_shutdown();
                            unidtk_api::log("mp3-player: the start finished after the exit began; stopped");
                        } else {
                            state.start_background_jobs();
                            if is_suspended() {
                                let _ = state.set_visualizer_enabled(false);
                                let _ = state.player.set_pause(true);
                            }
                            let player = state.player.clone();
                            *guard = Some(state);
                            // A listener can call back into `app_state` as soon as it sees the
                            // initial `player-state`, so release the module lock first.
                            drop(guard);
                            player.publish_ready();
                            unidtk_api::log("mp3-player: ready (auto-sync armed)");
                        }
                    }
                    Err(error) => unidtk_api::log(format!("mp3-player: start failed: {error}")),
                }
                starting.store(false, Ordering::SeqCst);
            });
        if let Err(error) = spawned {
            self.starting.store(false, Ordering::SeqCst);
            unidtk_api::log(format!("mp3-player: start thread failed: {error}"));
        }
    }
}

// ── Commands ────────────────────────────────────────────────────────────────
// The answers keep the shapes of the Tauri commands of the same names. A command
// before the background start published the state fails as "music core not ready yet".

/// Runs an async command body on the blocking thread the kernel dispatches on.
fn block<F: std::future::Future>(future: F) -> F::Output {
    unidtk_api::async_runtime::block_on(future)
}

unidtk_api::module_commands! {
    impl Mp3PlayerModule {
        read_ui "get_config" "Player settings" |this| Ok(crate::commands::get_config(&this.app_state()?));
        read_ui "get_config_path" "Where the player settings live" |this| Ok(crate::commands::get_config_path(&this.app_state()?));
        write "save_config" "Save player settings" |this, config: crate::library::config::AppConfig| crate::commands::save_config(&this.app_state()?, config);
        read_only "list_tracks" "Library tracks" |this, search: Option<String>, sort_key: Option<String>, sort_dir: Option<String>| block(crate::commands::list_tracks(&this.app_state()?, search, sort_key, sort_dir));
        read_ui "get_track" "One track" |this, track_id: String| block(crate::commands::get_track(&this.app_state()?, track_id));
        read_ui(long) "get_track_cover" "Local or cached cover art path for a track" |this, track_id: String, url: Option<String>| block(crate::commands::get_track_cover(&this.app_state()?, track_id, url));
        read_only "list_playlists" "Library playlists" |this| block(crate::commands::list_playlists(&this.app_state()?));
        read_ui "list_playlist_tracks" "Tracks of a playlist" |this, playlist_id: String, sort_key: Option<String>, sort_dir: Option<String>| block(crate::commands::list_playlist_tracks(&this.app_state()?, playlist_id, sort_key, sort_dir));
        write "sync_url" "Download a playlist or track from a URL" |this, url: String, name: Option<String>| block(crate::commands::sync_url(&this.app_state()?, url, name));
        write "sync_playlist" "Sync one playlist with its source" |this, playlist_id: String| block(crate::commands::sync_playlist(&this.app_state()?, playlist_id));
        write "sync_all" "Sync every playlist" |this| block(crate::commands::sync_all(&this.app_state()?));
        read_ui "sync_tasks" "Running and finished sync tasks" |this| block(crate::commands::sync_tasks(&this.app_state()?));
        write "sync_record" "Record a live interval of a source (offset back from the live edge, then length)" |this, task_id: String, duration_seconds: u64, ends_ago_seconds: Option<u64>| this.app_state()?.sync.start_recording(task_id, duration_seconds, ends_ago_seconds.unwrap_or(0));
        write "sync_cancel" "Cancel a download or live recording" |this, task_id: String| this.app_state()?.sync.cancel(task_id);
        write "sync_retry" "Retry a download or live recording" |this, task_id: String| this.app_state()?.sync.retry(task_id);
        write(long) "update_ytdlp" "Update yt-dlp" |this| block(crate::commands::update_ytdlp(&this.app_state()?));
        write "player_load_queue" "Play a list of tracks" |this, track_ids: Vec<String>, start_index: usize| block(crate::commands::player_load_queue(&this.app_state()?, track_ids, start_index));
        write "player_load_view_queue" "Play the tracks of a library view" |this, playlist_id: Option<String>, search: Option<String>, sort_key: Option<String>, sort_dir: Option<String>, start_index: usize| block(crate::commands::player_load_view_queue( &this.app_state()?, playlist_id, search, sort_key, sort_dir, start_index, ) );
        write "player_toggle_pause" "Pause or resume" |this| block(crate::commands::player_toggle_pause(&this.app_state()?));
        write "player_set_pause" "Pause or resume explicitly" |this, paused: bool| block(crate::commands::player_set_pause(&this.app_state()?, paused));
        write "player_seek" "Seek within the track" |this, seconds: f64| block(crate::commands::player_seek(&this.app_state()?, seconds));
        write "player_set_volume" "Player volume" |this, volume: f64| block(crate::commands::player_set_volume(&this.app_state()?, volume));
        write "player_next" "Next track" |this| block(crate::commands::player_next(&this.app_state()?));
        write "player_previous" "Previous track" |this| block(crate::commands::player_previous(&this.app_state()?));
        read_only "player_status" "Music player state" |this| Ok(crate::commands::player_status(&this.app_state()?));
        write "toggle_ai_dj" "Turn the AI DJ on or off" |this, enabled: bool| block(crate::commands::toggle_ai_dj(&this.app_state()?, enabled));
        read_only "ai_dj_status" "AI DJ state" |this| Ok(crate::commands::ai_dj_status(&this.app_state()?));
        write "ai_dj_model_download" "Download the AI DJ model into the data directory" |this| crate::commands::ai_dj_model_download();
        write "ai_dj_build_queue" "Order tracks with the AI DJ" |this, track_ids: Vec<String>| block(crate::commands::ai_dj_build_queue(&this.app_state()?, track_ids));
        read_ui "get_crossfade_duration" "Crossfade length" |this| Ok(crate::commands::get_crossfade_duration(&this.app_state()?));
        write "set_crossfade_duration" "Set the crossfade length" |this, seconds: f64| crate::commands::set_crossfade_duration(&this.app_state()?, seconds);
        write "check_track_finished" "Advance when the track has ended" |this| block(crate::commands::check_track_finished(&this.app_state()?));
        write(long) "analyze_tracks" "Analyze tracks not analyzed yet" |this| block(crate::commands::analyze_tracks(&this.app_state()?));
        write(long) "reanalyze_tracks" "Analyze every track again" |this| block(crate::commands::reanalyze_tracks(&this.app_state()?));
        read_ui "ai_dj_history" "AI DJ decisions so far" |this| Ok(crate::commands::ai_dj_history(&this.app_state()?));
        read_ui(long) "ai_dj_graph" "Similarity graph of the library" |this| block(crate::commands::ai_dj_graph(&this.app_state()?));
        write "ai_dj_undo" "Undo the last AI DJ step" |this| block(crate::commands::ai_dj_undo(&this.app_state()?));
        write "ai_dj_set_mode" "Set the AI DJ mode" |this, mode: String| block(crate::commands::ai_dj_set_mode(&this.app_state()?, mode));
        read_ui "ai_dj_get_mode" "AI DJ mode" |this| Ok(crate::commands::ai_dj_get_mode(&this.app_state()?));
        read_only "get_submodules" "Music submodule state" |this| Ok(crate::commands::get_submodules(&this.app_state()?));
        write "set_submodule_setting" "Change a submodule setting" |this, module: String, key: String, value: serde_json::Value| block(crate::commands::set_submodule_setting(&this.app_state()?, module, key, value));
        write "rename_playlist" "Rename a playlist" |this, playlist_id: String, name: String| block(crate::commands::rename_playlist(&this.app_state()?, playlist_id, name));
        write "delete_playlist" "Delete a playlist" |this, playlist_id: String| block(crate::commands::delete_playlist(&this.app_state()?, playlist_id));
    }
}

pub static MP3_PLAYER_DEPENDENCIES: &[unidtk_api::manifest::ModuleDependency] = &[
    unidtk_api::manifest::ModuleDependency {
        id: "libmpv",
        description: "libmpv media playback engine DLL",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::DynamicLibrary {
            file_name: "libmpv-2.dll",
            companions: &[],
            min_bytes: 10_000_000,
        },
    },
    unidtk_api::manifest::ModuleDependency {
        id: "onnxruntime",
        description: "ONNX Runtime CPU DLL (loaded lazily by AI DJ)",
        severity: unidtk_api::manifest::DependencySeverity::Optional,
        kind: unidtk_api::manifest::DependencyKind::DynamicLibrary {
            file_name: "onnxruntime.dll",
            companions: &[],
            min_bytes: 5_000_000,
        },
    },
    unidtk_api::manifest::ModuleDependency {
        id: "ai-dj-model",
        description: "MAEST Discogs ONNX model weights for AI DJ analysis",
        severity: unidtk_api::manifest::DependencySeverity::Optional,
        kind: unidtk_api::manifest::DependencyKind::ModelAsset {
            relative_path: "discogs-maest-129e/model.onnx",
            min_bytes: 100_000,
            companion_files: &[("discogs-maest-129e/model.onnx.data", 10_000_000)],
        },
    },
];

pub fn create_module() -> Box<dyn unidtk_api::Module> {
    Box::new(Mp3PlayerModule::new())
}

impl unidtk_api::Module for Mp3PlayerModule {
    fn id(&self) -> &'static str {
        "mp3-player"
    }

    fn dependencies(&self) -> &'static [unidtk_api::manifest::ModuleDependency] {
        MP3_PLAYER_DEPENDENCIES
    }

    fn init(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        if ctx.is_diagnostic() {
            let db = Database::new(ctx.into_db());
            let tracks = db
                .list_tracks(None)
                .map_err(|e| format!("mp3-player in-memory db test failed: {e}"))?;
            unidtk_api::log(format!(
                "mp3-player: diagnostic init OK (in-memory store functional, {} tracks)",
                tracks.len()
            ));
            return Ok(());
        }
        if !ctx.enabled() {
            unidtk_api::log("mp3-player: disabled — library not loaded");
            return Ok(());
        }
        self.start(ctx);
        Ok(())
    }

    fn begin_shutdown(&self) {
        begin_shutdown();
    }

    fn shutdown(&self, _budget: std::time::Duration) -> Result<(), String> {
        let mut guard = self.state.lock().map_err(|e| e.to_string())?;
        if let Some(state) = guard.take() {
            state.begin_shutdown();
        }
        Ok(())
    }

    fn commands(&self) -> &'static [unidtk_api::commands::CommandSpec] {
        Self::COMMANDS
    }

    fn dispatch(&self, cmd: &str, args: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
        self.dispatch_command(cmd, args)
    }

    /// A spectrum frame and the sync task list are readings: only the newest matters.
    fn state_events(&self) -> &'static [&'static str] {
        &["audio-bands", "sync-tasks", "player-state"]
    }

    /// `begin_shutdown` is one-way, so the switch stops the work by hand and
    /// keeps the state.
    fn suspend(&self) -> Result<(), String> {
        SUSPENDED.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(state) = self.state() {
            state.sync.cancel_recordings();
            state.set_visualizer_enabled(false)?;
            let _ = state.player.set_pause(true);
        }
        Ok(())
    }

    /// A player that was off since startup was never built, so it starts here.
    fn resume(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        SUSPENDED.store(false, std::sync::atomic::Ordering::SeqCst);
        match self.state() {
            Some(state) => state.set_visualizer_enabled(state.config.get().visualizer_enabled)?,
            None => self.start(ctx),
        }
        Ok(())
    }
}

// --- Config -----------------------------------------------------------------

pub fn get_config(state: &AppState) -> AppConfig {
    state.config.get()
}

pub fn get_config_path(state: &AppState) -> String {
    state.config.path().to_string_lossy().to_string()
}

pub fn save_config(
    state: &AppState,
    config: AppConfig,
) -> Result<AppConfig, String> {
    state.config.update(config)?;
    Ok(state.config.get())
}

// --- Submodules (settings for a future menu) --------------------------------

fn toggle_setting(
    key: &str,
    title: &str,
    value: bool,
    default: bool,
    applies: &str,
) -> serde_json::Value {
    serde_json::json!({
        "key": key,
        "title": title,
        "kind": "toggle",
        "value": value,
        "default": default,
        "applies": applies,
    })
}

/// Registry of submodules with typed settings and status; the settings menu (the bridge)
/// renders it. The shape is stable: each setting has `key`, `title`, `kind`
/// (`toggle|number|select`), `value`, `default`, `applies`
/// (`live|next_cycle|restart`) and, where needed, `min`/`max`/`step`/`unit`/`options`.
pub fn get_submodules(state: &AppState) -> serde_json::Value {
    let config = state.config.get();
    let ai_dj = ai_dj_status(state);
    let sync_running = state
        .sync
        .tasks()
        .iter()
        .any(|task| task.status != "done" && task.status != "error");
    let last_sync = state
        .db
        .list_playlists()
        .unwrap_or_default()
        .iter()
        .filter_map(|playlist| playlist.last_sync)
        .max();

    serde_json::json!({
        "submodules": [
            {
                "id": "ai_dj",
                "title": "AI DJ",
                "description": "Анализ библиотеки, умная очередь и переходы",
                "settings": [
                    toggle_setting("enabled", "Включён", ai_dj.enabled, false, "live"),
                    {
                        "key": "crossfade_seconds",
                        "title": "Кроссфейд",
                        "kind": "number",
                        "value": config.ai_dj_crossfade_seconds,
                        "default": 0.0,
                        "min": 0.0,
                        "max": 10.0,
                        "step": 0.5,
                        "unit": "с",
                        "applies": "live"
                    }
                ],
                "status": {
                    "running": ai_dj.is_analyzing,
                    "detail": format!(
                        "Проанализировано {} из {}",
                        ai_dj.analyzed_count, ai_dj.track_count
                    )
                }
            },
            {
                "id": "auto_sync",
                "title": "Авто-синхронизация",
                "description": "Сверка локальных плейлистов с их YouTube/YTM источниками",
                "settings": [
                    toggle_setting("enabled", "Включена", config.auto_sync_enabled, true, "next_cycle"),
                    {
                        "key": "interval_hours",
                        "title": "Интервал",
                        "kind": "number",
                        "value": config.auto_sync_interval_hours,
                        "default": 6.0,
                        "min": 0.25,
                        "max": 168.0,
                        "step": 0.25,
                        "unit": "ч",
                        "applies": "next_cycle"
                    }
                ],
                "status": {
                    "running": sync_running,
                    "detail": last_sync
                        .map(|ts| format!("Последняя синхронизация: {ts}"))
                        .unwrap_or_else(|| "Ещё не запускалась".to_string())
                }
            },
            {
                "id": "auto_update",
                "title": "Авто-обновление yt-dlp",
                "description": "Тихая проверка свежего yt-dlp не чаще раза в ~20 часов",
                "settings": [
                    toggle_setting("enabled", "Включено", config.auto_update_enabled, true, "live")
                ],
                "status": {
                    "running": false,
                    "detail": crate::sync::sync::ytdlp_last_update(&state.config)
                        .map(|ts| format!("Последняя проверка: {ts}"))
                        .unwrap_or_else(|| "Ещё не проверялось".to_string())
                }
            },
            {
                "id": "visualizer",
                "title": "Визуализатор",
                "description": "Захват системного звука (WASAPI loopback) для дуг и полос",
                "settings": [
                    toggle_setting("enabled", "Включён", config.visualizer_enabled, true, "live")
                ],
                "status": {
                    "running": state.visualizer_running(),
                    "detail": serde_json::Value::Null
                }
            }
        ]
    })
}

/// Targeted change of one submodule setting. Returns the updated value,
/// already normalized (`AppConfig::normalized` is the only owner of the
/// ranges), so the menu never shows something that is not in the config.
pub async fn set_submodule_setting(
    state: &AppState,
    module: String,
    key: String,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state = state.clone();
    unidtk_api::async_runtime::spawn_blocking(move || apply_submodule_setting(&state, &module, &key, value))
        .await
        .map_err(|e| e.to_string())?
}

fn apply_submodule_setting(
    state: &AppState,
    module: &str,
    key: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let as_bool = |value: &serde_json::Value| {
        value
            .as_bool()
            .ok_or_else(|| format!("{module}.{key}: ожидалось true/false"))
    };
    let as_f64 = |value: &serde_json::Value| {
        value
            .as_f64()
            .ok_or_else(|| format!("{module}.{key}: ожидалось число"))
    };

    let updated = match (module, key) {
        ("ai_dj", "enabled") => {
            let enabled = as_bool(&value)?;
            if enabled {
                state.player.enable_ai_dj()?;
            } else {
                state.player.disable_ai_dj()?;
            }
            let snapshot = state
                .config
                .mutate(|config| config.ai_dj_enabled = enabled)?;
            serde_json::json!(snapshot.ai_dj_enabled)
        }
        ("ai_dj", "crossfade_seconds") => {
            let seconds = as_f64(&value)?;
            let snapshot = state
                .config
                .mutate(|config| config.ai_dj_crossfade_seconds = seconds)?;
            let normalized = snapshot.ai_dj_crossfade_seconds;
            state.player.set_crossfade_duration(normalized)?;
            serde_json::json!(normalized)
        }
        ("auto_sync", "enabled") => {
            let enabled = as_bool(&value)?;
            let snapshot = state
                .config
                .mutate(|config| config.auto_sync_enabled = enabled)?;
            serde_json::json!(snapshot.auto_sync_enabled)
        }
        ("auto_sync", "interval_hours") => {
            let hours = as_f64(&value)?;
            let snapshot = state
                .config
                .mutate(|config| config.auto_sync_interval_hours = hours)?;
            serde_json::json!(snapshot.auto_sync_interval_hours)
        }
        ("auto_update", "enabled") => {
            let enabled = as_bool(&value)?;
            let snapshot = state
                .config
                .mutate(|config| config.auto_update_enabled = enabled)?;
            // Check immediately when enabled; the marker prevents running more often than every ~20 h.
            if enabled {
                unidtk_api::async_runtime::spawn(spawn_auto_update(state.config.clone()));
            }
            serde_json::json!(snapshot.auto_update_enabled)
        }
        ("visualizer", "enabled") => {
            let enabled = as_bool(&value)?;
            let snapshot = state
                .config
                .mutate(|config| config.visualizer_enabled = enabled)?;
            state.set_visualizer_enabled(snapshot.visualizer_enabled)?;
            serde_json::json!(snapshot.visualizer_enabled)
        }
        _ => return Err(format!("unknown submodule setting: {module}.{key}")),
    };

    Ok(serde_json::json!({ "module": module, "key": key, "value": updated }))
}

// --- Tracks / playlists -----------------------------------------------------

pub async fn list_tracks(
    state: &AppState,
    search: Option<String>,
    sort_key: Option<String>,
    sort_dir: Option<String>,
) -> Result<Vec<Track>, String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        db.list_tracks_sorted(search, sort_key.as_deref(), sort_dir.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn get_track(
    state: &AppState,
    track_id: String,
) -> Result<Option<Track>, String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || db.get_track(&track_id))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn get_track_cover(
    state: &AppState,
    track_id: String,
    url: Option<String>,
) -> Result<Option<String>, String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        crate::covers::resolve_track_cover(&db, &track_id, url.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn list_playlists(state: &AppState) -> Result<Vec<Playlist>, String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || db.list_playlists())
        .await
        .map_err(|e| e.to_string())?
}

/// Local playlist rename: the name is stored only in the library and survives
/// sync (sync does not overwrite a non-URL name with a URL name).
pub async fn rename_playlist(
    state: &AppState,
    playlist_id: String,
    name: String,
) -> Result<(), String> {
    let db = state.db.clone();
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("Пустое имя плейлиста".to_string());
    }
    unidtk_api::async_runtime::spawn_blocking(move || {
        db.set_playlist_metadata(&playlist_id, Some(&name), None)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Delete a playlist: its links and record; the files stay on disk.
pub async fn delete_playlist(state: &AppState, playlist_id: String) -> Result<(), String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || db.delete_playlist(&playlist_id))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn list_playlist_tracks(
    state: &AppState,
    playlist_id: String,
    sort_key: Option<String>,
    sort_dir: Option<String>,
) -> Result<Vec<Track>, String> {
    let db = state.db.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        db.list_playlist_tracks_sorted(&playlist_id, sort_key.as_deref(), sort_dir.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

// --- Sync -------------------------------------------------------------------

pub async fn sync_url(
    state: &AppState,
    url: String,
    name: Option<String>,
) -> Result<String, String> {
    let sync = state.sync.clone();
    unidtk_api::async_runtime::spawn_blocking(move || sync.start_url(url, name))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn sync_playlist(
    state: &AppState,
    playlist_id: String,
) -> Result<String, String> {
    let sync = state.sync.clone();
    unidtk_api::async_runtime::spawn_blocking(move || sync.start_existing_playlist(playlist_id))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn sync_all(state: &AppState) -> Result<Vec<String>, String> {
    let sync = state.sync.clone();
    unidtk_api::async_runtime::spawn_blocking(move || sync.start_all())
        .await
        .map_err(|e| e.to_string())?
}

pub async fn sync_tasks(state: &AppState) -> Result<Vec<SyncTask>, String> {
    let sync = state.sync.clone();
    unidtk_api::async_runtime::spawn_blocking(move || sync.tasks())
        .await
        .map_err(|e| e.to_string())
}

pub async fn update_ytdlp(state: &AppState) -> Result<String, String> {
    update_yt_dlp(state.config.clone()).await
}

#[cfg(test)]
mod live_recording_smoke_test {
    use super::*;
    use std::{fs, path::PathBuf, time::{Duration, SystemTime, UNIX_EPOCH}};

    struct TestLibrary(PathBuf);

    impl Drop for TestLibrary {
        fn drop(&mut self) {
            if let (Ok(directory), Ok(temp)) = (self.0.canonicalize(), std::env::temp_dir().canonicalize()) {
                if directory.parent() == Some(temp.as_path()) {
                    let _ = fs::remove_dir_all(directory);
                }
            }
        }
    }

    async fn wait_for_status(sync: &SyncManager, id: &str, expected: &str) -> SyncTask {
        let result = tokio::time::timeout(Duration::from_secs(300), async {
            loop {
                if let Some(task) = sync.tasks().into_iter().find(|task| task.id == id) {
                    if task.status == expected {
                        return task;
                    }
                    assert!(
                        !matches!(task.status.as_str(), "error" | "partial" | "cancelled" | "done"),
                        "expected {expected}, found {}: {:?}", task.status, task.message,
                    );
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await;
        result.unwrap_or_else(|_| {
            let _ = sync.cancel(id.to_string());
            panic!("Timed out waiting for {expected}");
        })
    }

    #[tokio::test]
    #[ignore = "requires a live YouTube URL, yt-dlp, FFmpeg and a configured browser profile"]
    async fn live_source_can_be_recorded_and_published() {
        let url = std::env::var("UNIDTK_MP3_TEST_LIVE_URL").expect("set UNIDTK_MP3_TEST_LIVE_URL");
        let dir = std::env::temp_dir().join(format!(
            "unidtk-live-test-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        fs::create_dir(&dir).unwrap();
        let library = TestLibrary(dir);
        let config = ConfigStore::for_test(library.0.join("config.toml"), {
            let mut config = AppConfig::for_test(library.0.join("music"));
            config.cookies_browser =
                std::env::var("UNIDTK_MP3_TEST_COOKIES_BROWSER").unwrap_or_else(|_| "firefox".into());
            config
        });
        let db = Database::new(crate::library::db::memory_module_db());
        let sync = SyncManager::new(db.clone(), config);

        let id = sync.start_url(url, None).unwrap();
        let resolved = wait_for_status(&sync, &id, "awaiting_duration").await;
        assert!(!resolved.label.starts_with("http"));
        assert!(db.list_playlists().unwrap().is_empty());
        let seconds: u64 = std::env::var("UNIDTK_MP3_TEST_RECORD_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(12);
        let ends_ago: u64 = std::env::var("UNIDTK_MP3_TEST_ENDS_AGO_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let id = sync.start_recording(id, seconds, ends_ago).unwrap();
        let completed = wait_for_status(&sync, &id, "done").await;
        assert_eq!(completed.progress_pct, Some(100.0));
        let playlists = db.list_playlists().unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].track_count, 1);
        assert!(db.playlist_is_recording(&playlists[0].id).unwrap());
        let tracks = db.list_playlist_tracks(&playlists[0].id).unwrap();
        assert_eq!(tracks[0].ext.as_deref(), Some("m4a"));
        assert!(fs::metadata(&tracks[0].path).unwrap().len() > 0);
        assert!(sync.start_all().unwrap().is_empty());
    }
}

// --- Player -----------------------------------------------------------------

pub async fn player_load_queue(
    state: &AppState,
    track_ids: Vec<String>,
    start_index: usize,
) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.load_queue(track_ids, start_index))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_load_view_queue(
    state: &AppState,
    playlist_id: Option<String>,
    search: Option<String>,
    sort_key: Option<String>,
    sort_dir: Option<String>,
    start_index: usize,
) -> Result<PlayerState, String> {
    let db = state.db.clone();
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        let tracks = match playlist_id {
            Some(id) => {
                db.list_playlist_tracks_sorted(&id, sort_key.as_deref(), sort_dir.as_deref())?
            }
            None => db.list_tracks_sorted(search, sort_key.as_deref(), sort_dir.as_deref())?,
        };
        player.load_tracks(tracks, start_index)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn player_toggle_pause(state: &AppState) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.toggle_pause())
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_set_pause(
    state: &AppState,
    paused: bool,
) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.set_pause(paused))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_seek(
    state: &AppState,
    seconds: f64,
) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.seek(seconds))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_set_volume(
    state: &AppState,
    volume: f64,
) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.set_volume(volume))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_next(state: &AppState) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.next())
        .await
        .map_err(|e| e.to_string())?
}

pub async fn player_previous(state: &AppState) -> Result<PlayerState, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.previous())
        .await
        .map_err(|e| e.to_string())?
}

pub fn player_status(state: &AppState) -> PlayerState {
    state.player.status()
}

// --- AI DJ -----------------------------------------------------------------

pub async fn toggle_ai_dj(
    state: &AppState,
    enabled: bool,
) -> Result<bool, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        if enabled {
            player.enable_ai_dj()?;
        } else {
            player.disable_ai_dj()?;
        }
        Ok(enabled)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct AiDjStatus {
    pub enabled: bool,
    /// Number of tracks in the library (from the tracks DB).
    pub track_count: usize,
    /// Number of tracks whose physical audio file exists on disk.
    pub reachable_count: usize,
    /// Number of tracks that have a stored AI-DJ embedding (analyzed).
    pub analyzed_count: usize,
    pub mode: String,
    pub is_analyzing: bool,
    pub current_analyzing_track: Option<String>,
    /// The AI DJ model is found and valid (shipped or downloaded) — the loader's predicate.
    pub model_present: bool,
    /// A model download is running right now (phase `"running"`).
    pub model_downloading: bool,
    /// Bytes downloaded so far in the current chain: finished files + the current `.part`.
    pub model_download_bytes_done: u64,
    /// Total size of the chain, when the server reported sizes.
    pub model_download_bytes_total: Option<u64>,
}

#[derive(Default)]
pub struct AnalysisProgress {
    pub is_analyzing: bool,
    pub current: usize,
    pub total: usize,
    pub current_track: Option<String>,
}

static ANALYSIS_PROGRESS: std::sync::RwLock<AnalysisProgress> = std::sync::RwLock::new(AnalysisProgress {
    is_analyzing: false,
    current: 0,
    total: 0,
    current_track: None,
});

pub fn ai_dj_status(state: &AppState) -> AiDjStatus {
    let all_tracks = state.db.list_tracks(None).unwrap_or_default();
    let library_count = all_tracks.len();
    let reachable_count = all_tracks.iter().filter(|t| std::path::Path::new(&t.path).exists()).count();
    let (is_analyzing, current_analyzing_track) = {
        let prog = ANALYSIS_PROGRESS.read().unwrap();
        (prog.is_analyzing, prog.current_track.clone())
    };

    let analyzed_count = {
        let ai_dj = state.player.ai_dj.lock();
        if let Ok(guard) = ai_dj {
            match guard.as_ref() {
                Some(dj) => dj.track_count(),
                // Engine not started — count from the store, without opening the file manually.
                None => crate::ai::ai_dj::analyzed_count(),
            }
        } else {
            0
        }
    };

    let (enabled, mode) = {
        let ai_dj = state.player.ai_dj.lock();
        let enabled = ai_dj.as_ref().map(|g| g.is_some()).unwrap_or(false);
        let mode = match state.player.ai_dj_get_mode() {
            crate::playback::player::AiDjMode::Smart => "smart",
            crate::playback::player::AiDjMode::Random => "random",
            crate::playback::player::AiDjMode::Sequential => "sequential",
        }.to_string();
        (enabled, mode)
    };

    let (model_present, model_downloading, model_download_bytes_done, model_download_bytes_total) = {
        let snap = crate::ai::model_fetch::snapshot();
        (
            crate::ai::model_fetch::is_model_present(),
            snap.phase == "running",
            snap.bytes_done,
            snap.bytes_total,
        )
    };

    AiDjStatus {
        enabled,
        track_count: library_count,
        reachable_count,
        analyzed_count,
        mode,
        is_analyzing,
        current_analyzing_track,
        model_present,
        model_downloading,
        model_download_bytes_done,
        model_download_bytes_total,
    }
}

/// Download the AI DJ model (`discogs-maest-129e`) into the data directory — triggered by an
/// explicit user action in the widget.
///
/// The reply is immediate: `{"result": "started" | "running" | "already_present"}`
/// plus a snapshot of the download state. The download itself runs in the background and
/// publishes progress as the `ai-dj-model` event. An error phase (`phase:"error"`) is not
/// returned in this reply; it lives in the event, the status, and `Snapshot.error`.
pub fn ai_dj_model_download() -> Result<serde_json::Value, String> {
    crate::ai::model_fetch::start_download()
}

pub fn get_crossfade_duration(state: &AppState) -> f64 {
    state.player.get_crossfade_duration().unwrap_or(0.0)
}

pub fn set_crossfade_duration(
    state: &AppState,
    seconds: f64,
) -> Result<f64, String> {
    state.player.set_crossfade_duration(seconds)?;
    state.player.get_crossfade_duration()
}

pub async fn ai_dj_undo(state: &AppState) -> Result<Option<PlayerState>, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.ai_dj_undo())
        .await
        .map_err(|e| e.to_string())?
}

pub async fn ai_dj_set_mode(
    state: &AppState,
    mode: String,
) -> Result<(), String> {
    let player = state.player.clone();
    let mode = match mode.as_str() {
        "smart" => crate::playback::player::AiDjMode::Smart,
        "random" => crate::playback::player::AiDjMode::Random,
        "sequential" => crate::playback::player::AiDjMode::Sequential,
        _ => return Err(format!("Unknown AI DJ mode: {mode}")),
    };
    unidtk_api::async_runtime::spawn_blocking(move || player.ai_dj_set_mode(mode))
        .await
        .map_err(|e| e.to_string())?
}

pub fn ai_dj_get_mode(state: &AppState) -> String {
    let mode = state.player.ai_dj_get_mode();
    match mode {
        crate::playback::player::AiDjMode::Smart => "smart",
        crate::playback::player::AiDjMode::Random => "random",
        crate::playback::player::AiDjMode::Sequential => "sequential",
    }
    .to_string()
}

pub async fn ai_dj_build_queue(
    state: &AppState,
    track_ids: Vec<String>,
) -> Result<Vec<String>, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        let ai_dj = player.ai_dj.lock().map_err(|e| e.to_string())?;
        let ai_dj = ai_dj.as_ref().ok_or("AI DJ not enabled")?;
        if ai_dj.track_count() == 0 {
            return Ok(track_ids);
        }
        Ok(ai_dj.build_playlist_queue(&track_ids))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn check_track_finished(state: &AppState) -> Result<bool, String> {
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || player.check_track_finished())
        .await
        .map_err(|e| e.to_string())?
}

static IS_ANALYZING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static IS_SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SUSPENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The user switched the module off: background jobs skip their work.
pub fn is_suspended() -> bool {
    SUSPENDED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Process exit has started: background workers must stop without waiting.
pub(crate) fn is_shutting_down() -> bool {
    IS_SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Either shutdown or module suspension is active: long background loops should stop.
pub(crate) fn should_stop_background() -> bool {
    is_shutting_down() || is_suspended()
}

/// Exit latch: stops the analysis loop without waiting for it (no joins at all —
/// exit must fit within the Windows shutdown time budget).
pub fn begin_shutdown() {
    IS_SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
}

struct AnalysisGuard;
impl Drop for AnalysisGuard {
    fn drop(&mut self) {
        IS_ANALYZING.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut p) = ANALYSIS_PROGRESS.write() {
            p.is_analyzing = false;
            p.current_track = None;
        }
        crate::ai::ai_dj::unload_session();
    }
}

fn run_analysis_loop(
    player: &crate::playback::player::PlayerManager,
    tracks: &[crate::library::db::Track],
) -> Result<usize, String> {

    let total = tracks.len();
    let mut analyzed = 0;
    let mut interrupted = false;
    let mut last_emit = std::time::Instant::now();

    for (idx, track) in tracks.iter().enumerate() {
        if should_stop_background() {
            interrupted = true;
            break;
        }
        let already_has = {
            let ai_dj_lock = player.ai_dj.lock().map_err(|e| e.to_string())?;
            ai_dj_lock.as_ref().map(|dj| dj.has_track(&track.id)).unwrap_or(false)
        };
        if already_has {
            analyzed += 1;
            continue;
        }

        let path = std::path::Path::new(&track.path);
        if !path.exists() {
            continue;
        }

        let track_name = track.title.clone();

        {
            if let Ok(mut p) = ANALYSIS_PROGRESS.write() {
                p.current = idx + 1;
                p.total = total;
                p.current_track = Some(track_name.clone());
            }
        }

        if last_emit.elapsed() >= std::time::Duration::from_millis(150) {
            unidtk_api::emit("ai-dj-progress", serde_json::json!({
                "is_analyzing": true,
                "current": idx + 1,
                "total": total,
                "track": track_name,
            }));
            last_emit = std::time::Instant::now();
        }

        match crate::ai::ai_dj::extract_analysis(path) {
            Ok((embedding, bpm, key)) => {
                if should_stop_background() {
                    interrupted = true;
                    break;
                }
                let mut ai_dj_lock = player.ai_dj.lock().map_err(|e| e.to_string())?;
                if let Some(dj) = ai_dj_lock.as_mut() {
                    let duration_ms = track.duration_s.map(|s| (s * 1000) as u64);
                    let analyzed_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let analysis = crate::ai::ai_dj::TrackAnalysis {
                        track_id: track.id.clone(),
                        bpm,
                        key,
                        duration_ms,
                        analyzed_at,
                    };
                    if dj.store_embedding(&track.id, &embedding, &analysis).is_ok() {
                        analyzed += 1;
                    }
                }
            }
            Err(e) => {
                eprintln!("Failed to analyze {}: {e}", track.id);
            }
        }
    }

    unidtk_api::emit("ai-dj-progress", serde_json::json!({
        "is_analyzing": false,
        "current": if interrupted { analyzed } else { total },
        "total": total,
        "interrupted": interrupted,
        "track": null,
    }));

    crate::ai::ai_dj::unload_session();

    Ok(analyzed)
}

pub async fn analyze_tracks(state: &AppState) -> Result<usize, String> {
    if should_stop_background() {
        return Err("AI DJ: модуль приостановлен или завершает работу".to_string());
    }
    let db = state.db.clone();
    let tracks = db.list_tracks(None)?;
    if tracks.is_empty() {
        return Ok(0);
    }

    // The model is required for analysis; if it is missing, return a readable error
    // instead of an obscure ONNX failure. We do not start a download here: it happens
    // only on an explicit user action.
    if !crate::ai::model_fetch::is_model_present() {
        return Err(
            "AI DJ: модель анализа не установлена — скачайте её кнопкой «Скачать модель» в виджете"
                .to_string(),
        );
    }

    if IS_ANALYZING
        .compare_exchange(false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst)
        .is_err()
    {
        return Err("AI DJ: анализ аудиотеки уже выполняется в фоновом режиме".to_string());
    }

    if let Ok(mut p) = ANALYSIS_PROGRESS.write() {
        p.is_analyzing = true;
        p.current = 0;
        p.total = tracks.len();
        p.current_track = Some("Инициализация...".to_string());
    }

    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        let _guard = AnalysisGuard;

        // Ensure AiDj is initialized and session is ready under short lock
        {
            let mut ai_dj_lock = player.ai_dj.lock().map_err(|e| e.to_string())?;
            if ai_dj_lock.is_none() {
                let mut new_dj =
                    crate::ai::ai_dj::AiDj::new(crate::ai::ai_dj::ai_dj_store()?);
                let _ = new_dj.load();
                *ai_dj_lock = Some(new_dj);
            }
            let ai_dj = ai_dj_lock.as_mut().ok_or("AI DJ not initialized")?;
            ai_dj.ensure_session_ready()?;
        }

        run_analysis_loop(&player, &tracks)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn reanalyze_tracks(state: &AppState) -> Result<usize, String> {
    if should_stop_background() {
        return Err("AI DJ: модуль приостановлен или завершает работу".to_string());
    }
    let db = state.db.clone();
    let tracks = db.list_tracks(None)?;
    if tracks.is_empty() {
        return Ok(0);
    }

    // As with the first analysis: the model must be in place; there is no auto-download
    // here. A repeated-analysis request without the model gets a clear error,
    // rather than starting a 331 MB download in the background.
    if !crate::ai::model_fetch::is_model_present() {
        return Err(
            "AI DJ: модель анализа не установлена — скачайте её кнопкой «Скачать модель» в виджете"
                .to_string(),
        );
    }

    if IS_ANALYZING
        .compare_exchange(false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst)
        .is_err()
    {
        return Err("AI DJ: анализ аудиотеки уже выполняется в фоновом режиме".to_string());
    }

    if let Ok(mut p) = ANALYSIS_PROGRESS.write() {
        p.is_analyzing = true;
        p.current = 0;
        p.total = tracks.len();
        p.current_track = Some("Сброс кэша...".to_string());
    }

    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        let _guard = AnalysisGuard;

        // Clear existing embeddings and ensure session ready under short lock
        {
            let mut ai_dj_lock = player.ai_dj.lock().map_err(|e| e.to_string())?;
            if let Some(ref mut dj) = *ai_dj_lock {
                dj.clear()?;
            } else {
                let mut new_dj =
                    crate::ai::ai_dj::AiDj::new(crate::ai::ai_dj::ai_dj_store()?);
                let _ = new_dj.load();
                new_dj.clear()?;
                *ai_dj_lock = Some(new_dj);
            }
            let ai_dj = ai_dj_lock.as_mut().ok_or("AI DJ not initialized")?;
            ai_dj.ensure_session_ready()?;
        }

        run_analysis_loop(&player, &tracks)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn ai_dj_history(
    state: &AppState,
) -> Vec<serde_json::Value> {
    let ai_dj = state.player.ai_dj.lock();
    match ai_dj {
        Ok(guard) => match guard.as_ref() {
            Some(dj) => dj.get_history(),
            None => vec![],
        },
        Err(_) => vec![],
    }
}

pub async fn ai_dj_graph(
    state: &AppState,
) -> Result<crate::ai::ai_dj::SimilarityGraph, String> {
    let db = state.db.clone();
    let player = state.player.clone();
    unidtk_api::async_runtime::spawn_blocking(move || {
        // list_tracks is a full bincode read of the library: keep it inside
        // spawn_blocking so it does not block the async thread.
        let tracks = db.list_tracks(None).unwrap_or_default();
        let ai_dj_lock = player.ai_dj.lock().map_err(|e| e.to_string())?;
        if let Some(dj) = ai_dj_lock.as_ref() {
            return Ok(dj.build_similarity_graph(&tracks, 3));
        }
        drop(ai_dj_lock);

        let ai_dj_store = crate::ai::ai_dj::ai_dj_store()?;
        // Check the cache before loading embeddings: the popup opens often,
        // but the analysis changes rarely.
        if let Some(graph) = crate::ai::ai_dj::AiDj::cached_graph(&ai_dj_store, &tracks) {
            return Ok(graph);
        }
        let mut dj = crate::ai::ai_dj::AiDj::new(ai_dj_store);
        let _ = dj.load();
        Ok(dj.build_similarity_graph(&tracks, 3))
    })
    .await
    .map_err(|e| e.to_string())?
}
