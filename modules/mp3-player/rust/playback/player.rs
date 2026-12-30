use super::engine::AudioEngine;
use crate::{
    ai::ai_dj::AiDj,
    library::config::ConfigStore,
    library::db::{Database, Track},
};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Notify the Android media session (lockscreen / notification controls) about
/// the current playback state. No-op on Windows and when no platform bridge is
/// installed. Looks up title/artist from the library DB by track id.
#[cfg(not(windows))]
fn notify_android_media(db: &Database, state: &PlayerState) {
    let Some(platform) = unidtk_api::android_bridge::platform() else {
        return;
    };
    let (title, artist) = match state.current_track_id.as_deref() {
        Some(id) => match db.get_track(id) {
            Ok(Some(track)) => (
                track.title.clone(),
                track.artist.clone().unwrap_or_default(),
            ),
            _ => (String::new(), String::new()),
        },
        None => (String::new(), String::new()),
    };
    let playing = state.running && !state.paused;
    let duration_ms = (state.duration * 1000.0) as i64;
    let position_ms = (state.time_pos * 1000.0) as i64;
    platform.update_media_playback(&title, &artist, playing, duration_ms, position_ms);
}

#[cfg(windows)]
fn notify_android_media(_db: &Database, _state: &PlayerState) {}

/// Stop the Android media session service (on player stop / module shutdown).
#[cfg(not(windows))]
fn stop_android_media_service() {
    if let Some(platform) = unidtk_api::android_bridge::platform() {
        platform.stop_media_service();
    }
}

#[cfg(windows)]
fn stop_android_media_service() {}

/// Public wrapper for `stop_android_media_service` (used by `commands::AppState::begin_shutdown`).
pub fn stop_android_media_service_pub() {
    stop_android_media_service();
}

/// AI DJ playback modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiDjMode {
    /// Smart mode: AI DJ picks tracks based on similarity.
    Smart,
    /// Random mode: pick random tracks from library.
    Random,
    /// Sequential mode: play tracks in order.
    Sequential,
}

impl Default for AiDjMode {
    fn default() -> Self {
        Self::Smart
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerState {
    /// Monotonic publication revision within this player instance. Commands, the initial
    /// snapshot and `player-state` use the same number; a reconnect must also compare the
    /// kernel instance because a new process starts a new counter.
    #[serde(default)]
    pub revision: u64,
    pub running: bool,
    pub paused: bool,
    pub time_pos: f64,
    pub duration: f64,
    pub volume: f64,
    pub queue: Vec<String>,
    pub current_index: Option<usize>,
    pub current_track_id: Option<String>,
    pub status: String,
    pub ai_dj_enabled: bool,
    pub ai_dj_mode: AiDjMode,
    pub ai_dj_history: Vec<String>,
    pub crossfade_duration: f64,
    /// Last player error message (decode/device failure etc.), cleared on success.
    pub last_error: Option<String>,
    #[serde(default)]
    pub is_playlist_session: bool,
}

#[derive(Default)]
struct PlayerInner {
    /// True while a track session is open inside `AudioEngine`.
    active: bool,
    /// Changes when playback is replaced. A slow earlier load must not replace a newer one.
    generation: u64,
    /// A new track is being prepared. EOF cannot be inferred from the temporary empty slot.
    loading: bool,
}

/// Serialises snapshots and their delivery without holding a lock across `emit`, whose
/// synchronous subscribers are allowed to call the player again. The state event keeps only
/// the newest waiting snapshot when a subscriber or the transport is slow.
#[derive(Default)]
struct Announcements {
    revision: u64,
    ready: bool,
    delivering: bool,
    pending: Option<PlayerState>,
}

#[derive(Default)]
struct PlayerClock {
    last_tick: Option<Instant>,
    /// Last time we polled engine EOF (rate-limit the auto-advance probe).
    last_auto_advance_check: Option<Instant>,
    /// Set when an AI DJ auto-advance failed: the same call is not repeated before it.
    auto_advance_backoff_until: Option<Instant>,
}

/// How long a failed AI DJ auto-advance is left alone before the next try.
const AUTO_ADVANCE_BACKOFF: Duration = Duration::from_secs(30);

fn backoff_active(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|until| now < until)
}

#[derive(Clone)]
pub struct PlayerManager {
    inner: Arc<Mutex<PlayerInner>>,
    engine: Arc<AudioEngine>,
    state: Arc<Mutex<PlayerState>>,
    clock: Arc<Mutex<PlayerClock>>,
    announcements: Arc<Mutex<Announcements>>,
    /// Kept for future audio options sourced from config.
    #[allow(dead_code)]
    config: ConfigStore,
    db: Database,
    pub ai_dj: Arc<Mutex<Option<AiDj>>>,
}

impl PlayerManager {
    pub fn new(config: ConfigStore, db: Database) -> Self {
        let manager = Self {
            inner: Arc::new(Mutex::new(PlayerInner::default())),
            engine: Arc::new(AudioEngine::new()),
            state: Arc::new(Mutex::new(PlayerState::default())),
            clock: Arc::new(Mutex::new(PlayerClock {
                last_tick: None,
                last_auto_advance_check: None,
                auto_advance_backoff_until: None,
            })),
            announcements: Arc::new(Mutex::new(Announcements::default())),
            config,
            db,
            ai_dj: Arc::new(Mutex::new(None)),
        };

        // Background EOF monitor: auto-advances tracks even when UI is minimized (document.hidden)
        let pm = manager.clone();
        let _ = std::thread::Builder::new()
            .name("player-eof-monitor".to_string())
            .spawn(move || {
                while Arc::strong_count(&pm.inner) > 1 {
                    if crate::commands::is_shutting_down() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    if !crate::commands::should_stop_background() {
                        pm.maybe_auto_advance_eof();
                    }
                }
            });

        // Android lockscreen/notification media controls → player transport.
        // Payload: {"action": "play"|"pause"|"toggle"|"next"|"prev"|"stop"}.
        {
            let pm = manager.clone();
            unidtk_api::subscribe("android-media-control", move |payload| {
                let action = payload
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match action {
                    "play" => {
                        let _ = pm.set_pause(false);
                    }
                    "pause" => {
                        let _ = pm.set_pause(true);
                    }
                    "toggle" => {
                        let _ = pm.toggle_pause();
                    }
                    "next" => {
                        let _ = pm.next();
                    }
                    "prev" => {
                        let _ = pm.previous();
                    }
                    "stop" => {
                        let _ = pm.set_pause(true);
                        stop_android_media_service();
                    }
                    _ => {}
                }
            });
        }

        manager
    }

    /// Enable AI DJ mode — loads the similarity graph from redb.
    pub fn enable_ai_dj(&self) -> Result<(), String> {
        let mut ai_dj_lock = self.ai_dj.lock().map_err(|e| e.to_string())?;
        if ai_dj_lock.is_none() {
            let mut ai_dj = AiDj::new(crate::ai::ai_dj::ai_dj_store()?);
            ai_dj.load()?;
            *ai_dj_lock = Some(ai_dj);
        }
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let changed = !state.ai_dj_enabled;
        state.ai_dj_enabled = true;
        drop(state);
        drop(ai_dj_lock);
        self.engine.queue_next(None);
        if changed {
            self.announce();
        }
        Ok(())
    }

    /// Disable AI DJ mode.
    pub fn disable_ai_dj(&self) -> Result<(), String> {
        let mut ai_dj_lock = self.ai_dj.lock().map_err(|e| e.to_string())?;
        *ai_dj_lock = None;
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let changed = state.ai_dj_enabled;
        state.ai_dj_enabled = false;
        drop(state);
        drop(ai_dj_lock);
        if changed {
            self.announce();
        }
        Ok(())
    }

    /// Get the next track from AI DJ (if enabled).
    pub fn ai_dj_next_track(&self) -> Result<Option<String>, String> {
        let ai_dj_lock = self.ai_dj.lock().map_err(|e| e.to_string())?;
        let ai_dj = match ai_dj_lock.as_ref() {
            Some(dj) => dj,
            None => return Ok(None),
        };
        let (current_id, queue, history, is_playlist_session) = {
            let state = self.state.lock().map_err(|e| e.to_string())?;
            (
                state.current_track_id.clone(),
                state.queue.clone(),
                state.ai_dj_history.clone(),
                state.is_playlist_session,
            )
        };
        let current_id = match current_id {
            Some(id) => id,
            None => return Ok(None),
        };
        let is_playlist_mode = is_playlist_session && queue.len() > 1;
        let pool = if is_playlist_mode { Some(queue.as_slice()) } else { None };
        let exclude: Vec<String> = if is_playlist_mode {
            let win = (queue.len().saturating_sub(1)).max(1);
            history.iter().rev().take(win).cloned().collect()
        } else {
            history
        };
        Ok(ai_dj.next_track_scoped(&current_id, crate::ai::ai_dj::EnergyCurve::Any, &exclude, pool))
    }

    /// Set crossfade duration in seconds (0.0 - 10.0).
    pub fn set_crossfade_duration(&self, seconds: f64) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let value = seconds.clamp(0.0, 10.0);
        let changed = state.crossfade_duration != value;
        state.crossfade_duration = value;
        drop(state);
        if changed {
            self.announce();
        }
        Ok(())
    }

    /// Get current crossfade duration in seconds.
    pub fn get_crossfade_duration(&self) -> Result<f64, String> {
        let state = self.state.lock().map_err(|e| e.to_string())?;
        Ok(state.crossfade_duration)
    }

    /// Undo last AI DJ track selection — go back to previous track.
    pub fn ai_dj_undo(&self) -> Result<Option<PlayerState>, String> {
        let prev_id = {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            if state.ai_dj_history.is_empty() {
                return Ok(None);
            }
            state.ai_dj_history.pop()
        };

        if let Some(id) = prev_id {
            if let Ok(Some(track)) = self.db.get_track(&id) {
                if Path::new(&track.path).exists() {
                    let queue = vec![id.clone()];
                    return Ok(Some(self.play_index(&queue, &[track], 0)?));
                }
            }
        }
        Ok(None)
    }

    /// Set AI DJ playback mode.
    pub fn ai_dj_set_mode(&self, mode: AiDjMode) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        let changed = state.ai_dj_mode != mode;
        state.ai_dj_mode = mode;
        drop(state);
        if changed {
            self.announce();
        }
        Ok(())
    }

    /// Get current AI DJ mode.
    pub fn ai_dj_get_mode(&self) -> AiDjMode {
        self.state
            .lock()
            .map(|s| s.ai_dj_mode)
            .unwrap_or_default()
    }

    pub fn load_queue(
        &self,
        track_ids: Vec<String>,
        start_index: usize,
    ) -> Result<PlayerState, String> {
        let tracks = self.db.get_tracks_by_ids(&track_ids)?;
        self.load_tracks(tracks, start_index)
    }

    pub fn load_tracks(
        &self,
        tracks: Vec<Track>,
        start_index: usize,
    ) -> Result<PlayerState, String> {
        if tracks.is_empty() {
            return Err("Queue is empty".to_string());
        }
        let mut playable = Vec::new();
        let mut selected_playable_index = None;
        let mut next_playable_index = None;
        for (index, track) in tracks.into_iter().enumerate() {
            if !Path::new(&track.path).exists() {
                continue;
            }
            let playable_index = playable.len();
            if index == start_index {
                selected_playable_index = Some(playable_index);
            } else if index > start_index && next_playable_index.is_none() {
                next_playable_index = Some(playable_index);
            }
            playable.push(track);
        }
        if playable.is_empty() {
            return Err("None of the selected tracks exist on disk".to_string());
        }
        let start_index = selected_playable_index
            .or(next_playable_index)
            .unwrap_or_else(|| playable.len().saturating_sub(1));
        let queue_ids: Vec<String> = playable.iter().map(|t| t.id.clone()).collect();
        {
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.is_playlist_session = queue_ids.len() > 1;
            // The session's starting track goes into history. Without it, the first AI transition
            // after a manual next returns to the same track (A-B-A loop: "Prospal → A Kind of Deutsch → Prospal"
            // from a live session; "Prospal" is a transliterated track title).
            if let Some(start_id) = queue_ids.get(start_index) {
                state.ai_dj_history.push(start_id.clone());
                if state.ai_dj_history.len() > 50 {
                    state.ai_dj_history.remove(0);
                }
            }
        }
        self.play_index(&queue_ids, &playable, start_index)
    }

    /// Play a track through the pure-Rust audio engine starting at a given position.
    fn play_index_track_at(
        &self,
        queue_ids: &[String],
        index: usize,
        track: &Track,
        start_seconds: f64,
    ) -> Result<PlayerState, String> {
        let path = track.path.clone();
        let id = track.id.clone();
        let db_duration = track
            .duration_s
            .map(|seconds| seconds as f64)
            .unwrap_or(0.0);

        let (volume, ai_dj_enabled) = {
            let state = self.state.lock().expect("player state lock poisoned");
            (state.volume, state.ai_dj_enabled)
        };

        // Reserve this replacement before probing/opening the file. An older load that finishes
        // after a newer request must not install its state over the newer track.
        let generation = self.begin_track_replacement();

        self.engine.set_volume(volume);
        self.engine.set_mute(false);
        let opened = match self.engine.open_track(Path::new(&path), start_seconds) {
            Ok(info) => info,
            Err(e) => {
                self.fail_track_replacement(generation, &e);
                return Err(e);
            }
        };
        let duration = if opened.duration_secs > 0.0 {
            opened.duration_secs
        } else {
            db_duration
        };

        // Publish active session and its matching track while holding both locks: a status
        // sample cannot read the new session against the old track (or the converse).
        {
            let mut inner = self.inner.lock().expect("player inner lock poisoned");
            if inner.generation != generation {
                return Err("playback was replaced while this track was loading".into());
            }
            inner.active = true;
            inner.loading = false;
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.running = true;
            state.paused = false;
            state.time_pos = start_seconds;
            state.duration = duration;
            state.queue = queue_ids.to_vec();
            state.current_index = Some(index);
            state.current_track_id = Some(id);
            state.status = "playing".to_string();
            state.last_error = None;
        }
        self.queue_next_gapless_for_index(queue_ids, index, ai_dj_enabled);
        let _ = self.db.record_play(track.id.as_str());
        self.mark_clock_running();
        Ok(self.announce())
    }

    fn queue_next_gapless_for_index(
        &self,
        queue_ids: &[String],
        index: usize,
        ai_dj_enabled: bool,
    ) {
        if ai_dj_enabled {
            self.engine.queue_next(None);
            return;
        }
        if let Some(next_id) = queue_ids.get(index + 1) {
            if let Ok(Some(next_track)) = self.db.get_track(next_id) {
                let next_path = Path::new(&next_track.path);
                if next_path.exists() {
                    self.engine.queue_next(Some(next_path));
                    return;
                }
            }
        }
        self.engine.queue_next(None);
    }

    fn play_index_track(
        &self,
        queue_ids: &[String],
        index: usize,
        track: &Track,
    ) -> Result<PlayerState, String> {
        self.play_index_track_at(queue_ids, index, track, 0.0)
    }

    /// Load one track and stash the full queue in state.
    fn play_index(
        &self,
        queue_ids: &[String],
        playable: &[Track],
        index: usize,
    ) -> Result<PlayerState, String> {
        let track = playable
            .get(index)
            .ok_or_else(|| "Track index out of range".to_string())?;
        self.play_index_track_at(queue_ids, index, track, 0.0)
    }

    fn jump_relative(&self, delta: i64) -> Result<PlayerState, String> {
        let (queue, current) = {
            let state = self.state.lock().expect("player state lock poisoned");
            (state.queue.clone(), state.current_index)
        };
        if queue.is_empty() {
            return Err("Queue is empty".to_string());
        }
        let current = current.unwrap_or(0) as i64;
        let len = queue.len() as i64;
        let step = if delta >= 0 { 1 } else { -1 };
        let mut attempts = 0;
        let mut idx = (current + delta).rem_euclid(len);

        while attempts < len {
            let id = &queue[idx as usize];
            if let Some(track) = self.db.get_track(id)? {
                if Path::new(&track.path).exists() {
                    return self.play_index_track(&queue, idx as usize, &track);
                }
            }
            idx = (idx + step).rem_euclid(len);
            attempts += 1;
        }

        if let Ok(mut state) = self.state.lock() {
            state.paused = true;
            state.time_pos = 0.0;
            state.status = "idle".to_string();
        }
        Ok(self.announce())
    }

    pub fn toggle_pause(&self) -> Result<PlayerState, String> {
        let paused = !self.status().paused;
        self.set_pause(paused)
    }

    pub fn set_pause(&self, paused: bool) -> Result<PlayerState, String> {
        let (current_id, current_idx, queue, time_pos, duration) = {
            let state = self.state.lock().expect("player state lock poisoned");
            (
                state.current_track_id.clone(),
                state.current_index,
                state.queue.clone(),
                state.time_pos,
                state.duration,
            )
        };

        if !paused {
            // Check if the audio engine currently holds a live track (not idle / not EOF).
            let engine_alive = {
                let inner = self.inner.lock().expect("player inner lock poisoned");
                inner.active && self.engine.is_active()
            };

            if !engine_alive {
                // If we have a current track and it exists on disk, start/resume it
                if let Some(id) = &current_id {
                    if let Ok(Some(track)) = self.db.get_track(id) {
                        if Path::new(&track.path).exists() {
                            let idx = current_idx.unwrap_or(0);
                            let resume_pos = if duration > 0.0 && time_pos < (duration - 1.0).max(0.0) {
                                time_pos
                            } else {
                                0.0
                            };
                            return self.play_index_track_at(&queue, idx, &track, resume_pos);
                        }
                    }
                }

                // If no current track but queue has items
                if !queue.is_empty() {
                    let idx = current_idx.unwrap_or(0);
                    if let Some(id) = queue.get(idx) {
                        if let Ok(Some(track)) = self.db.get_track(id) {
                            if Path::new(&track.path).exists() {
                                return self.play_index_track(&queue, idx, &track);
                            }
                        }
                    }
                }

                // Fallback to library tracks if queue is empty
                if let Ok(tracks) = self.db.list_tracks(None) {
                    let playable: Vec<Track> = tracks
                        .into_iter()
                        .filter(|t| Path::new(&t.path).exists())
                        .collect();
                    if !playable.is_empty() {
                        return self.load_tracks(playable, 0);
                    }
                }
                return Err("No tracks in queue or library to play".to_string());
            } else {
                self.engine.set_paused(false);
            }
        } else {
            self.engine.set_paused(true);
        }

        {
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.paused = paused;
            state.status = if paused { "paused" } else { "playing" }.to_string();
        }
        if paused {
            self.mark_clock_paused();
        } else {
            self.mark_clock_running();
        }
        Ok(self.announce())
    }

    pub fn seek(&self, seconds: f64) -> Result<PlayerState, String> {
        let seconds = seconds.max(0.0);
        let (current_id, current_idx, queue, is_running) = {
            let state = self.state.lock().expect("player state lock poisoned");
            (
                state.current_track_id.clone(),
                state.current_index,
                state.queue.clone(),
                state.running && !state.paused,
            )
        };

        let engine_alive = {
            let inner = self.inner.lock().expect("player inner lock poisoned");
            inner.active && self.engine.is_active()
        };
        let seek_ok = if engine_alive {
            self.engine.seek(seconds).is_ok()
        } else {
            false
        };

        if !seek_ok && is_running {
            if let Some(id) = &current_id {
                if let Ok(Some(track)) = self.db.get_track(id) {
                    if Path::new(&track.path).exists() {
                        let idx = current_idx.unwrap_or(0);
                        let _ = self.play_index_track_at(&queue, idx, &track, seconds);
                    }
                }
            }
        }

        {
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.time_pos = seconds;
        }
        self.mark_clock_running_if_playing();
        Ok(self.announce())
    }

    pub fn set_volume(&self, volume: f64) -> Result<PlayerState, String> {
        let volume = volume.clamp(0.0, 100.0);
        {
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.volume = volume;
        }
        self.engine.set_volume(volume);
        Ok(self.announce())
    }

    pub fn next(&self) -> Result<PlayerState, String> {
        // AI DJ mode: get next track from AI DJ if enabled
        let ai_dj_next = {
            let state = self.state.lock().expect("player state lock poisoned");
            if state.ai_dj_enabled {
                drop(state);
                self.ai_dj_next_track().ok().flatten()
            } else {
                None
            }
        };

        if let Some(next_id) = ai_dj_next {
            // Find the track in DB and play it
            if let Ok(Some(track)) = self.db.get_track(&next_id) {
                if Path::new(&track.path).exists() {
                    let (mut queue, is_playlist_session) = {
                        let state = self.state.lock().expect("player state lock poisoned");
                        (state.queue.clone(), state.is_playlist_session)
                    };
                    if !queue.contains(&next_id) {
                        queue.push(next_id.clone());
                    }
                    let mut target_idx = queue.iter().position(|id| id == &next_id).unwrap_or(queue.len() - 1);

                    // Dynamic sliding window on non-playlist queues (cap at 50 tracks)
                    if !is_playlist_session && queue.len() > 50 {
                        let excess = queue.len() - 50;
                        queue.drain(0..excess);
                        target_idx = target_idx.saturating_sub(excess);
                    }

                    let result = self.play_index_track_at(&queue, target_idx, &track, 0.0)?;
                    // Add to AI DJ history (capped at 50)
                    let mut state = self.state.lock().expect("player state lock poisoned");
                    state.ai_dj_history.push(next_id);
                    if state.ai_dj_history.len() > 50 {
                        state.ai_dj_history.remove(0);
                    }
                    return Ok(result);
                } else {
                    // Path does not exist on disk: record in history to avoid retry loop
                    let mut state = self.state.lock().expect("player state lock poisoned");
                    state.ai_dj_history.push(next_id);
                }
            } else {
                // Missing track in DB: record in history to avoid retry loop
                let mut state = self.state.lock().expect("player state lock poisoned");
                state.ai_dj_history.push(next_id);
            }
        }

        // Standard behavior
        let queue_is_empty = {
            let state = self.state.lock().expect("player state lock poisoned");
            state.queue.is_empty()
        };
        if queue_is_empty {
            if let Ok(tracks) = self.db.list_tracks(None) {
                let playable: Vec<Track> = tracks
                    .into_iter()
                    .filter(|t| Path::new(&t.path).exists())
                    .collect();
                if !playable.is_empty() {
                    return self.load_tracks(playable, 0);
                }
            }
        }
        self.jump_relative(1)
    }

    pub fn previous(&self) -> Result<PlayerState, String> {
        let queue_is_empty = {
            let state = self.state.lock().expect("player state lock poisoned");
            state.queue.is_empty()
        };
        if queue_is_empty {
            if let Ok(tracks) = self.db.list_tracks(None) {
                let playable: Vec<Track> = tracks
                    .into_iter()
                    .filter(|t| Path::new(&t.path).exists())
                    .collect();
                if !playable.is_empty() {
                    return self.load_tracks(playable, 0);
                }
            }
        }
        self.jump_relative(-1)
    }

    /// Publishes the initial snapshot only after the module has installed its `AppState`.
    /// A subscriber that hears readiness can therefore immediately call `player_status`.
    pub fn publish_ready(&self) {
        self.queue_announcement(true);
    }

    /// Publishes a change. Playback mutations release their state locks before reaching here.
    fn announce(&self) -> PlayerState {
        self.queue_announcement(false)
    }

    fn queue_announcement(&self, ready: bool) -> PlayerState {
        let (state, deliver) = {
            let mut announcements = self.announcements.lock().unwrap_or_else(|e| e.into_inner());
            announcements.ready |= ready;
            let mut state = self.sample();
            if announcements.ready {
                announcements.revision = announcements.revision.saturating_add(1);
                state.revision = announcements.revision;
                announcements.pending = Some(state.clone());
                let deliver = !announcements.delivering;
                announcements.delivering = true;
                (state, deliver)
            } else {
                state.revision = announcements.revision;
                (state, false)
            }
        };
        if deliver {
            // No player lock is held during emit: an in-process subscriber can re-enter.
            loop {
                let next = {
                    let mut announcements = self.announcements.lock().unwrap_or_else(|e| e.into_inner());
                    match announcements.pending.take() {
                        Some(next) => next,
                        None => {
                            announcements.delivering = false;
                            break;
                        }
                    }
                };
                if let Ok(payload) = serde_json::to_value(&next) {
                    unidtk_api::emit("player-state", payload);
                }
                notify_android_media(&self.db, &next);
            }
        }
        state
    }

    pub fn status(&self) -> PlayerState {
        // EOF can itself publish through `next`; do not hold the publication lock here.
        self.maybe_auto_advance_eof();
        let announcements = self.announcements.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.sample();
        state.revision = announcements.revision;
        state
    }

    /// A single coherent sample of the engine and track. The lock order is
    /// announcements -> inner -> state -> clock; state updates use inner -> state.
    fn sample(&self) -> PlayerState {
        let inner = self.inner.lock().expect("player inner lock poisoned");
        let (real_pos, real_dur) = if inner.active && !inner.loading {
            let pos = self.engine.position_secs();
            let dur = self.engine.duration_secs();
            (Some(pos), (dur > 0.0).then_some(dur))
        } else {
            (None, None)
        };

        let mut state = self.state.lock().expect("player state lock poisoned");
        if let Some(dur) = real_dur {
            if dur.is_finite() && dur > 0.0 {
                state.duration = dur;
            }
        }

        if state.running && !state.paused && !inner.loading {
            match real_pos {
                Some(pos) if pos.is_finite() && pos >= 0.0 => {
                    state.time_pos = pos.min(if state.duration > 0.0 { state.duration } else { pos });
                    if let Ok(mut clock) = self.clock.lock() {
                        clock.last_tick = Some(Instant::now());
                    }
                }
                _ => {
                    let now = Instant::now();
                    let mut clock = self.clock.lock().expect("player clock lock poisoned");
                    if let Some(last_tick) = clock.last_tick {
                        state.time_pos += now.duration_since(last_tick).as_secs_f64();
                        if state.duration > 0.0 {
                            state.time_pos = state.time_pos.min(state.duration);
                        }
                    }
                    clock.last_tick = Some(now);
                }
            }
        }
        state.clone()
    }

    /// Apply any completed gapless track transition reported by `AudioEngine` so queue state
    /// and subscribers match the track currently audible at the output.
    fn sync_gapless_transitions(&self) {
        let transitions = self.engine.take_gapless_transitions();
        if transitions.is_empty() {
            return;
        }
        let mut last_applied: Option<(Vec<String>, usize, String, bool)> = None;
        {
            let inner = self.inner.lock().expect("player inner lock poisoned");
            if inner.loading || !inner.active {
                return;
            }
            let mut state = self.state.lock().expect("player state lock poisoned");
            if !state.running || state.paused {
                return;
            }
            for tr in transitions {
                let next_idx = state.current_index.unwrap_or(0) + 1;
                if let Some(next_id) = state.queue.get(next_idx).cloned() {
                    if let Some(prev_id) = state.current_track_id.clone() {
                        let _ = self.db.record_play(&prev_id);
                    }
                    state.current_index = Some(next_idx);
                    state.current_track_id = Some(next_id.clone());
                    state.time_pos = 0.0;
                    if tr.duration_secs > 0.0 {
                        state.duration = tr.duration_secs;
                    }
                    state.ai_dj_history.push(next_id.clone());
                    if state.ai_dj_history.len() > 50 {
                        state.ai_dj_history.remove(0);
                    }
                    last_applied = Some((
                        state.queue.clone(),
                        next_idx,
                        next_id,
                        state.ai_dj_enabled,
                    ));
                }
            }
        }
        if let Some((queue_ids, idx, next_id, ai_dj_enabled)) = last_applied {
            let _ = self.db.record_play(&next_id);
            self.queue_next_gapless_for_index(&queue_ids, idx, ai_dj_enabled);
            self.mark_clock_running();
            self.announce();
        }
    }

    /// If the current track reached EOF, advance to the next track (or stop
    /// cleanly at the end of the queue). Rate-limited to ~2 Hz. No state lock
    /// is held on entry; this method locks internally as needed.
    fn maybe_auto_advance_eof(&self) {
        // Rate limit: at most once every 500ms.
        let now = Instant::now();
        if let Ok(mut clock) = self.clock.lock() {
            if let Some(last) = clock.last_auto_advance_check {
                if now.duration_since(last) < Duration::from_millis(500) {
                    return;
                }
            }
            clock.last_auto_advance_check = Some(now);
            if backoff_active(clock.auto_advance_backoff_until, now) {
                return;
            }
        }

        self.sync_gapless_transitions();

        // Take the active flag and its track together. A replacement's temporary empty slot
        // is not EOF, and a slow probe of an older generation must not stop a newer track.
        let (generation, eof, queue_len, cur, cur_id, mode, ai_dj_enabled) = {
            let inner = self.inner.lock().expect("player inner lock poisoned");
            let s = self.state.lock().expect("player state lock poisoned");
            if inner.loading || !s.running || s.paused || s.current_track_id.is_none() {
                return;
            }
            let eof = if inner.active {
                self.engine.is_eof()
            } else {
                true
            };
            (inner.generation, eof, s.queue.len(), s.current_index.unwrap_or(0),
                s.current_track_id.clone(), s.ai_dj_mode, s.ai_dj_enabled)
        };
        if !eof {
            // A track is playing again (the user moved on): a past failure is forgotten.
            if let Ok(mut clock) = self.clock.lock() {
                clock.auto_advance_backoff_until = None;
            }
            return;
        }
        // Don't act on a probe that was superseded while its locks were released.
        if self.inner.lock().expect("player inner lock poisoned").generation != generation {
            return;
        }
        if ai_dj_enabled {
            if let Some(ref id) = cur_id {
                let _ = self.db.record_play(id);
            }
            let result = match mode {
                AiDjMode::Smart => self.next(),
                AiDjMode::Random => self.ai_dj_play_random(),
                AiDjMode::Sequential => self.jump_relative(1),
            };
            match result {
                Ok(_) => {
                    unidtk_api::log("player: AI DJ auto-advanced after EOF");
                    return;
                }
                Err(e) => {
                    unidtk_api::log(format!(
                        "player: AI DJ auto-advance failed: {e}; next try in {} s",
                        AUTO_ADVANCE_BACKOFF.as_secs()
                    ));
                    if let Ok(mut clock) = self.clock.lock() {
                        clock.auto_advance_backoff_until = Some(Instant::now() + AUTO_ADVANCE_BACKOFF);
                    }
                    return;
                }
            }
        }

        // Standard non-AI DJ behavior: stop at end of queue
        if queue_len == 0 || cur + 1 >= queue_len {
            if self.finish_eof(generation, cur_id.as_deref()) {
                if let Some(ref id) = cur_id {
                    let _ = self.db.record_play(id);
                }
                unidtk_api::log(
                    format!("player: EOF at end of queue (len={queue_len} idx={cur}) — stopping"),
                );
            }
            return;
        }

        let result = self.next();
        match result {
            Ok(_) => unidtk_api::log("player: auto-advanced after EOF"),
            Err(e) => unidtk_api::log(
                format!("player: auto-advance failed: {e}"),
            ),
        }
    }

    /// Commits end-of-queue only if the probe still refers to the current session and track.
    fn finish_eof(&self, generation: u64, track_id: Option<&str>) -> bool {
        let should_stop = {
            let mut inner = self.inner.lock().expect("player inner lock poisoned");
            let mut state = self.state.lock().expect("player state lock poisoned");
            if inner.loading || inner.generation != generation || !state.running || state.paused
                || state.current_track_id.as_deref() != track_id
            {
                return false;
            }
            state.running = false;
            state.paused = true;
            state.time_pos = state.duration;
            state.status = "stopped".to_string();
            state.current_track_id = None;
            inner.generation = inner.generation.wrapping_add(1);
            inner.active = false;
            true
        };
        if should_stop {
            self.engine.stop();
            stop_android_media_service();
        }
        self.mark_clock_paused();
        self.announce();
        true
    }

    /// Check if the current track has finished playing and auto-advance via AI DJ.
    /// Returns true if auto-advance was triggered.
    pub fn check_track_finished(&self) -> Result<bool, String> {
        let (ai_dj_enabled, engine_running) = {
            let state = self.state.lock().expect("player state lock poisoned");
            (
                state.ai_dj_enabled,
                state.running && !state.paused,
            )
        };

        if !ai_dj_enabled || !engine_running {
            return Ok(false);
        }

        // Check if the audio engine reached EOF (track finished).
        let finished = {
            let inner = self.inner.lock().expect("player inner lock poisoned");
            if inner.active {
                self.engine.is_eof()
            } else {
                true
            }
        };

        if finished {
            self.maybe_auto_advance_eof();
            return Ok(true);
        }

        Ok(false)
    }

    /// Play a random track from the library (Random mode).
    fn ai_dj_play_random(&self) -> Result<PlayerState, String> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let tracks = self.db.list_tracks(None)?;
        let playable: Vec<Track> = tracks
            .into_iter()
            .filter(|t| Path::new(&t.path).exists())
            .collect();
        if playable.is_empty() {
            return Err("No playable tracks".to_string());
        }
        // Simple random selection based on timestamp
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let idx = ts as usize % playable.len();
        let track = &playable[idx];
        let mut queue = {
            let state = self.state.lock().expect("player state lock poisoned");
            state.queue.clone()
        };
        if !queue.contains(&track.id) {
            queue.push(track.id.clone());
        }
        let target_idx = queue.iter().position(|id| id == &track.id).unwrap_or(queue.len() - 1);
        self.play_index_track_at(&queue, target_idx, track, 0.0)
    }

    fn begin_track_replacement(&self) -> u64 {
        let generation = {
            let mut inner = self.inner.lock().expect("player inner lock poisoned");
            inner.generation = inner.generation.wrapping_add(1);
            inner.loading = true;
            inner.active = false;
            inner.generation
        };
        // Stop old output outside the lock so worker/driver sync never stalls lock holders.
        self.engine.stop();
        generation
    }

    fn fail_track_replacement(&self, generation: u64, error: &str) {
        {
            let mut inner = self.inner.lock().expect("player inner lock poisoned");
            if inner.generation != generation {
                return;
            }
            inner.loading = false;
            inner.active = false;
            let mut state = self.state.lock().expect("player state lock poisoned");
            state.running = false;
            state.status = "error".to_string();
            state.last_error = Some(error.to_string());
        }
        self.mark_clock_paused();
        self.announce();
    }

    fn mark_clock_running(&self) {
        if let Ok(mut clock) = self.clock.lock() {
            clock.last_tick = Some(Instant::now());
        }
    }

    fn mark_clock_paused(&self) {
        if let Ok(mut clock) = self.clock.lock() {
            clock.last_tick = None;
        }
    }

    fn mark_clock_running_if_playing(&self) {
        let is_playing = self
            .state
            .lock()
            .map(|state| state.running && !state.paused)
            .unwrap_or(false);
        if is_playing {
            self.mark_clock_running();
        }
    }
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            revision: 0,
            running: false,
            paused: true,
            time_pos: 0.0,
            duration: 0.0,
            volume: 100.0,
            queue: Vec::new(),
            current_index: None,
            current_track_id: None,
            status: "stopped".to_string(),
            ai_dj_enabled: false,
            ai_dj_mode: AiDjMode::Smart,
            ai_dj_history: Vec::new(),
            crossfade_duration: 0.0,
            last_error: None,
            is_playlist_session: false,
        }
    }
}



fn _command_label() {}

// Ensure unused imports don't cause warnings
#[allow(dead_code)]
fn _ensure_unused_imports_used() {
    let _ = SystemTime::now();
    let _ = UNIX_EPOCH;
    let _ = Duration::from_secs(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ai_dj_mode_default() {
        let mode = AiDjMode::default();
        assert_eq!(mode, AiDjMode::Smart);
    }

    #[test]
    fn test_ai_dj_mode_serialization() {
        let mode = AiDjMode::Smart;
        let json = serde_json::to_string(&mode).unwrap();
        let deserialized: AiDjMode = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, AiDjMode::Smart);
    }

    #[test]
    fn test_player_state_default_ai_dj() {
        let state = PlayerState::default();
        assert!(!state.ai_dj_enabled);
        assert_eq!(state.ai_dj_mode, AiDjMode::Smart);
        assert!(state.ai_dj_history.is_empty());
    }

    /// The playlist's starting track must be recorded in `ai_dj_history`: without it, the
    /// first transition after a manual next returns to the same track (A-B-A —
    /// "Prospal → A Kind of Deutsch → Prospal" from a live session on 27.09).
    #[test]
    fn test_load_queue_records_session_start_in_history() {
        // load_tracks filters by file existence, so we create a real file.
        let dir = std::env::temp_dir().join(format!("unidtk-hist-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("start.mp3");
        std::fs::write(&file, b"not really audio").expect("temp file");

        let db = Database::new(crate::library::db::memory_module_db());
        db.upsert_track(
            "pl_test",
            0,
            &crate::library::db::DownloadedTrack {
                id: "start_id".to_string(),
                title: "Start".to_string(),
                artist: None,
                album: None,
                duration_s: Some(1),
                path: file.to_string_lossy().into_owned(),
                ext: Some("mp3".to_string()),
                filesize: None,
                thumbnail_path: None,
            },
        )
        .expect("upsert_track");

        let pm = PlayerManager::new(ConfigStore::load_or_default(), db);
        // In the test environment opening fails cleanly on invalid/non-audio bytes,
        // so the session-start record must be written before playback is started.
        let _ = pm.load_queue(vec!["start_id".to_string()], 0);

        let state = pm.state.lock().expect("state lock");
        assert_eq!(
            state.ai_dj_history.last().map(String::as_str),
            Some("start_id"),
            "session start must be recorded in ai_dj_history, got {:?}",
            state.ai_dj_history
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ai_dj_set_mode() {
        // This test requires a database, so we just verify the mode enum works
        let _modes = [
            AiDjMode::Smart,
            AiDjMode::Random,
            AiDjMode::Sequential,
        ];
        for mode in &_modes {
            let json = serde_json::to_string(mode).unwrap();
            let _: AiDjMode = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn test_player_volume_clamping() {
        let db = Database::new(crate::library::db::memory_module_db());
        let config = ConfigStore::load_or_default();
        let player = PlayerManager::new(config, db);

        // Volume clamp upper
        let state = player.set_volume(150.0).unwrap();
        assert_eq!(state.volume, 100.0);

        // Volume clamp lower
        let state = player.set_volume(-20.0).unwrap();
        assert_eq!(state.volume, 0.0);

        // Normal volume
        let state = player.set_volume(42.5).unwrap();
        assert_eq!(state.volume, 42.5);
    }

    #[test]
    fn announcements_wait_for_publish_ready_and_increment_revision() {
        let db = Database::new(crate::library::db::memory_module_db());
        let player = PlayerManager::new(ConfigStore::load_or_default(), db);

        // Before readiness, changes keep revision 0 and do not emit premature snapshots.
        assert_eq!(player.set_volume(50.0).unwrap().revision, 0);
        assert_eq!(player.status().revision, 0);

        // Publishing readiness starts the monotonic revision sequence.
        player.publish_ready();
        let r1 = player.status().revision;
        assert_eq!(r1, 1);

        let after_vol = player.set_volume(65.0).unwrap();
        assert!(after_vol.revision > r1);
        let r2 = after_vol.revision;

        player.set_crossfade_duration(3.5).unwrap();
        let r3 = player.status().revision;
        assert!(r3 > r2);

        // No-op write does not bump revision.
        player.set_crossfade_duration(3.5).unwrap();
        assert_eq!(player.status().revision, r3);

        player.ai_dj_set_mode(AiDjMode::Random).unwrap();
        assert!(player.status().revision > r3);
    }

    #[test]
    fn finish_eof_rejects_stale_generation_or_loading_replacement() {
        let db = Database::new(crate::library::db::memory_module_db());
        let player = PlayerManager::new(ConfigStore::load_or_default(), db);
        player.publish_ready();

        let generation = {
            let inner = player.inner.lock().unwrap();
            let mut state = player.state.lock().unwrap();
            state.running = true;
            state.paused = false;
            state.duration = 120.0;
            state.current_track_id = Some("track-a".into());
            state.status = "playing".into();
            inner.generation
        };

        // Wrong generation or wrong track id cannot stop current playback.
        assert!(!player.finish_eof(generation.wrapping_add(1), Some("track-a")));
        assert!(!player.finish_eof(generation, Some("track-b")));
        assert!(player.state.lock().unwrap().running);

        // Starting a replacement sets `loading = true` and advances generation; EOF is rejected.
        let replacement_gen = player.begin_track_replacement();
        assert_ne!(replacement_gen, generation);
        assert!(!player.finish_eof(generation, Some("track-a")));
        assert!(!player.finish_eof(replacement_gen, Some("track-a")));
        // While loading, status() must not mistake the cleared active slot for EOF.
        assert!(player.status().running);

        // Clearing `loading` lets a matching generation commit EOF cleanly and advance revision.
        player.inner.lock().unwrap().loading = false;
        let rev_before = player.announcements.lock().unwrap().revision;
        assert!(player.finish_eof(replacement_gen, Some("track-a")));
        let stopped = player.status();
        assert!(!stopped.running);
        assert!(stopped.paused);
        assert_eq!(stopped.status, "stopped");
        assert_eq!(stopped.current_track_id, None);
        assert!(stopped.revision > rev_before);
    }
}
