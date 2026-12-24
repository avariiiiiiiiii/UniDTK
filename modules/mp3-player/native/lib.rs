//! The music player's native half (`r[modules.vertical-slice]`): the page's circular card,
//! audio-reactive arcs, library popup (with Add-URL sync and playlist context menu),
//! settings popup (mode selector, AI DJ indexing and model download), and off-thread
//! similarity graph (`modules/mp3-player/ui`) as a widget of the shell's contract.

pub mod card;
pub mod covers;
pub mod graph;
pub mod library;
pub mod logic;
mod menu_settings;
pub mod settings;
pub mod state;
mod sync_queue;

use std::time::{Duration, Instant};

use rune::el::El;
use rune::live::Live;
use serde_json::{json, Value};
use unidtk_shell::widget::{Act, Init, LocalTime, Placement, View, Widget, WidgetType};

use crate::covers::CoverStore;
use crate::graph::{GraphState, GRAPH_POPUP_SIZE};
use crate::library::{pick_ai_dj_seed, shuffle_ids, time_seed, LibraryState, POPUP_SIZE};
use crate::logic::{
    fallback_bands, held_bands, nudge_volume, ring_share, Bands, Envelope, ARC_FRAME_MS,
    ARC_REST, VOLUME_TOAST_MS,
};
use crate::settings::{PlayMode, SettingsState};
use crate::state::Playback;

/// The kernel's player events: the bands for the arcs, the play state, the sync tasks, the
/// AI DJ's analysis and model download.
pub static WIDGET: WidgetType = WidgetType {
    id: "mp3-player",
    events: &["audio-bands", "player-state", "sync-tasks", "ai-dj-progress", "ai-dj-model"],
    make,
    settings: Some(menu_settings::make),
    overlay_only: false,
};

const ZONE_FLASH_MS: u64 = 120;
const NAV_DEBOUNCE_MS: u64 = 250;
const PLAY_DEBOUNCE_MS: u64 = 250;
const RING_TICK: Duration = Duration::from_millis(250);
const STATUS_RESYNC: Duration = Duration::from_secs(5);
const GRAPH_POLL: Duration = Duration::from_millis(30);

fn make(init: &Init<'_>) -> Box<dyn Widget> {
    let mut player = Player::new();
    player.sync(init.record);
    Box::new(player)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneFlash {
    Prev,
    Play,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerChrome {
    Bare,
    Card,
    Disc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivePopup {
    Library,
    Settings,
}

pub struct Player {
    pub playback: Playback,
    pub covers: CoverStore,
    pub library: LibraryState,
    pub settings: SettingsState,
    pub graph: GraphState,
    pub auto_shuffle: bool,
    pub ai_dj_pref: bool,
    pub chrome: PlayerChrome,
    ai_dj_restored: bool,
    ai_dj_status_fetched: bool,
    pub popup: Option<ActivePopup>,
    pub ring_trim: Live<[f32; 2]>,
    pub arc_scale: [Live<f32>; 3],
    pub arc_opacity: [Live<f32>; 3],
    envelope: Envelope,
    arc_energy: f64,
    last_bands: Option<(Bands, Instant)>,
    last_arc_step: Instant,
    last_ring_tick: Instant,
    last_status_sync: Instant,
    started_at: Instant,
    noise_seed: u64,
    volume_toast: Option<(u8, Instant)>,
    zone_flash: Option<(ZoneFlash, Instant)>,
    nav_until: Option<Instant>,
    play_until: Option<Instant>,
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Player {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            playback: Playback::new(now),
            covers: CoverStore::default(),
            library: LibraryState::default(),
            settings: SettingsState::default(),
            graph: GraphState::new(),
            auto_shuffle: false,
            ai_dj_pref: false,
            chrome: PlayerChrome::Bare,
            ai_dj_restored: false,
            ai_dj_status_fetched: false,
            popup: None,
            ring_trim: Live::new([0.0, 0.0]),
            arc_scale: [
                Live::new(ARC_REST.scale as f32),
                Live::new(ARC_REST.scale as f32),
                Live::new(ARC_REST.scale as f32),
            ],
            arc_opacity: [
                Live::new(ARC_REST.opacity as f32),
                Live::new(ARC_REST.opacity as f32),
                Live::new(ARC_REST.opacity as f32),
            ],
            envelope: Envelope::default(),
            arc_energy: 0.0,
            last_bands: None,
            last_arc_step: now,
            last_ring_tick: now,
            last_status_sync: now,
            started_at: now,
            noise_seed: 0x9e37_79b9_7f4a_7c15,
            volume_toast: None,
            zone_flash: None,
            nav_until: None,
            play_until: None,
        }
    }

    pub fn is_zone_flashing(&self, zone: ZoneFlash) -> bool {
        self.zone_flash.is_some_and(|(z, until)| z == zone && Instant::now() < until)
    }

    pub fn active_volume_toast(&self) -> Option<u8> {
        let (vol, until) = self.volume_toast?;
        (Instant::now() < until).then_some(vol)
    }

    pub fn ai_dj_badge_active(&self) -> bool {
        self.playback.ai_dj_enabled() || self.ai_dj_pref
    }

    fn flash_zone(&mut self, zone: ZoneFlash) {
        self.zone_flash = Some((zone, Instant::now() + Duration::from_millis(ZONE_FLASH_MS)));
    }

    fn update_ring_live(&self, now: Instant) {
        let dur = self.playback.effective_duration();
        let share = ring_share(self.playback.position(now), dur);
        self.ring_trim.set([0.0, share]);
    }

    fn next_noise(&mut self) -> [f64; 3] {
        let mut out = [0.0; 3];
        for slot in &mut out {
            self.noise_seed ^= self.noise_seed << 13;
            self.noise_seed ^= self.noise_seed >> 7;
            self.noise_seed ^= self.noise_seed << 17;
            *slot = ((self.noise_seed & 0xffff) as f64 / 65535.0) - 0.5;
        }
        out
    }

    fn step_arcs(&mut self, now: Instant) {
        let delta_ms = now.saturating_duration_since(self.last_arc_step).as_secs_f64() * 1000.0;
        self.last_arc_step = now;
        let held = held_bands(
            self.last_bands
                .map(|(b, at)| (b, now.saturating_duration_since(at).as_secs_f64() * 1000.0)),
        );
        let playing = self.playback.playing();
        let active = held.is_some() || playing;
        let seconds = now.saturating_duration_since(self.started_at).as_secs_f64();
        let bands = match held {
            Some(b) => b,
            None if playing => {
                let noise = self.next_noise();
                fallback_bands(seconds, noise)
            }
            None => [0.0; 3],
        };
        let (looks, energy) = self.envelope.step(bands, active, delta_ms.max(1.0), seconds);
        self.arc_energy = energy;
        for i in 0..3 {
            self.arc_scale[i].set(looks[i].scale as f32);
            self.arc_opacity[i].set(looks[i].opacity as f32);
        }
    }

    fn apply_audio_bands(&mut self, payload: &Value, now: Instant) {
        let bass = payload["bass"].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
        let mid = payload["mid"].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
        let treble = payload["treble"].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
        let silent = bass <= 1e-4 && mid <= 1e-4 && treble <= 1e-4;
        if silent && !self.playback.playing() {
            // End-of-audio silence frame from loopback: drop the 900 ms hold right away
            // so the arcs decay cleanly to rest instead of breathing in silence.
            self.last_bands = None;
            if self.arc_energy > 0.0 {
                self.step_arcs(now);
            }
            return;
        }
        self.last_bands = Some(([bass, mid, treble], now));
        if now.saturating_duration_since(self.last_arc_step).as_secs_f64() * 1000.0 >= ARC_FRAME_MS * 0.85 {
            // Updates Live<f32> handles directly: zero view rebuild / zero Taffy layout!
            self.step_arcs(now);
        }
    }

    fn fetch_status(&mut self, act: &mut Act<'_>) {
        self.last_status_sync = Instant::now();
        let req = self.playback.status_request();
        act.call("player_status", json!({}), move |player: &mut Player, result, act| {
            if let Ok(state) = result {
                let now = Instant::now();
                let prev_track = player.playback.track_id().map(str::to_string);
                if player.playback.status_reply(req, &state, now) {
                    player.after_playback_update(prev_track.as_deref(), now, act);
                    act.redraw();
                }
            }
        });
    }

    fn after_playback_update(&mut self, prev_track: Option<&str>, now: Instant, act: &mut Act<'_>) {
        self.update_ring_live(now);
        let current = self.playback.track_id().map(str::to_string);
        if let Some(ref id) = current {
            let need_meta = prev_track != Some(id.as_str()) || self.playback.track().is_none();
            if need_meta {
                self.covers.ensure_track(id, self.playback.track(), act);
                if let Some(req) = self.playback.track_request() {
                    let track_id = id.clone();
                    act.call("get_track", json!({ "trackId": track_id }), move |player: &mut Player, result, act| {
                        if let Ok(track) = result {
                            if player.playback.track_reply(&req, track) {
                                if let Some(tid) = player.playback.track_id().map(str::to_string) {
                                    let t = player.playback.track().cloned();
                                    player.covers.ensure_track(&tid, t.as_ref(), act);
                                }
                                player.update_ring_live(Instant::now());
                                act.redraw();
                            }
                        }
                    });
                }
            }
        }
        if self.playback.ai_dj_enabled() && !self.ai_dj_status_fetched {
            self.ai_dj_status_fetched = true;
            self.settings.refresh_status(act);
        } else if !self.playback.ai_dj_enabled() {
            self.ai_dj_status_fetched = false;
        }
    }

    pub fn press_prev(&mut self, act: &mut Act<'_>) {
        let now = Instant::now();
        if self.nav_until.is_some_and(|until| now < until) {
            return;
        }
        self.nav_until = Some(now + Duration::from_millis(NAV_DEBOUNCE_MS));
        self.flash_zone(ZoneFlash::Prev);
        let req = self.playback.status_request();
        act.call("player_previous", json!({}), move |player: &mut Player, result, act| {
            match result {
                Ok(state) => {
                    let now = Instant::now();
                    let prev = player.playback.track_id().map(str::to_string);
                    if player.playback.status_reply(req, &state, now) {
                        player.after_playback_update(prev.as_deref(), now, act);
                    }
                }
                Err(err) => act.error(format!("Музыка: {err}")),
            }
            act.redraw();
        });
    }

    pub fn press_next(&mut self, act: &mut Act<'_>) {
        let now = Instant::now();
        if self.nav_until.is_some_and(|until| now < until) {
            return;
        }
        self.nav_until = Some(now + Duration::from_millis(NAV_DEBOUNCE_MS));
        self.flash_zone(ZoneFlash::Next);
        let req = self.playback.status_request();
        act.call("player_next", json!({}), move |player: &mut Player, result, act| {
            match result {
                Ok(state) => {
                    let now = Instant::now();
                    let prev = player.playback.track_id().map(str::to_string);
                    if player.playback.status_reply(req, &state, now) {
                        player.after_playback_update(prev.as_deref(), now, act);
                    }
                }
                Err(err) => act.error(format!("Музыка: {err}")),
            }
            act.redraw();
        });
    }

    pub fn press_play(&mut self, act: &mut Act<'_>) {
        let now = Instant::now();
        if self.play_until.is_some_and(|until| now < until) {
            return;
        }
        self.play_until = Some(now + Duration::from_millis(PLAY_DEBOUNCE_MS));
        self.flash_zone(ZoneFlash::Play);
        let next_playing = !self.playback.playing();
        self.playback.set_optimistic_playing(next_playing, now);
        let req = self.playback.status_request();
        act.call("player_toggle_pause", json!({}), move |player: &mut Player, result, act| {
            match result {
                Ok(state) => {
                    let now = Instant::now();
                    let prev = player.playback.track_id().map(str::to_string);
                    if player.playback.status_reply(req, &state, now) {
                        player.after_playback_update(prev.as_deref(), now, act);
                    }
                }
                Err(err) => act.error(format!("Музыка: {err}")),
            }
            act.redraw();
        });
    }

    pub fn toggle_library(&mut self, origin: Placement, act: &mut Act<'_>) {
        if self.popup == Some(ActivePopup::Library) {
            self.close_overlay(act);
            return;
        }
        self.graph.close_view();
        self.popup = Some(ActivePopup::Library);
        self.library.open(act);
        act.open_overlay(origin, 75.0, POPUP_SIZE);
    }

    pub fn toggle_settings(&mut self, origin: Placement, act: &mut Act<'_>) {
        if self.popup == Some(ActivePopup::Settings) {
            self.close_overlay(act);
            return;
        }
        self.library.dismiss_context_menu(act);
        self.library.context_menu_closing = None;
        self.library.rename = None;
        self.graph.close_view();
        self.popup = Some(ActivePopup::Settings);
        self.settings.refresh_status(act);
        act.open_overlay(origin, 75.0, POPUP_SIZE);
    }

    pub fn close_overlay(&mut self, act: &mut Act<'_>) {
        self.library.dismiss_context_menu(act);
        self.library.context_menu_closing = None;
        self.library.finish_rename(false, act);
        self.graph.close_view();
        act.close();
    }

    pub fn select_mode(&mut self, mode: PlayMode, act: &mut Act<'_>) {
        if self.settings.mode_switching {
            return;
        }
        let (want_shuffle, want_ai_dj) = mode.flags();
        let (prev_shuffle, prev_ai_dj) = (self.auto_shuffle, self.ai_dj_pref);
        self.auto_shuffle = want_shuffle;
        self.ai_dj_pref = want_ai_dj;
        self.settings.mode_switching = true;
        // Backend answers first; roll back on refusal so saved mode and UI never diverge.
        act.call("toggle_ai_dj", json!({ "enabled": want_ai_dj }), move |player: &mut Player, result, act| {
            player.settings.mode_switching = false;
            match result {
                Ok(_) => {
                    act.save(json!({ "autoShuffle": want_shuffle, "aiDj": want_ai_dj }));
                    if want_ai_dj {
                        player.settings.refresh_status(act);
                    }
                }
                Err(err) => {
                    player.auto_shuffle = prev_shuffle;
                    player.ai_dj_pref = prev_ai_dj;
                    act.error(format!("AI DJ: {err}"));
                }
            }
            act.redraw();
        });
    }

    pub fn play_playlist(&mut self, playlist_id: &str, act: &mut Act<'_>) {
        if let Some((index, playlist)) = self.library.playlists.iter().enumerate().find(|(_, playlist)| {
            playlist["id"].as_str() == Some(playlist_id) && playlist["track_count"].as_u64() == Some(0)
        }) {
            let title = crate::logic::playlist_name(playlist, index);
            let source = playlist["source_url"].as_str().filter(|value| !value.is_empty()).map(str::to_string);
            self.library.open_empty_playlist(playlist_id, title, source, act);
            return;
        }
        if self.library.loading_playlist_id.is_some() {
            return;
        }
        let pid = playlist_id.to_string();
        let want_shuffle = self.auto_shuffle;
        let want_ai_dj = self.ai_dj_pref;
        self.library.play_generation = self.library.play_generation.wrapping_add(1);
        let generation = self.library.play_generation;
        self.library.loading_playlist_id = Some(pid.clone());
        act.call("list_playlist_tracks", json!({ "playlistId": pid }), move |player: &mut Player, result, act| {
            if player.library.play_generation != generation {
                return;
            }
            match result {
                Ok(Value::Array(tracks)) => {
                    let mut track_ids: Vec<String> = tracks
                        .into_iter()
                        .filter_map(|t| t["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
                        .collect();
                    if track_ids.is_empty() {
                        player.library.loading_playlist_id = None;
                        act.toast("В плейлисте пока нет скачанных треков");
                        act.redraw();
                        return;
                    }
                    if want_shuffle {
                        track_ids = shuffle_ids(track_ids, time_seed());
                        player.load_queue(track_ids, 0, true, act);
                    } else if want_ai_dj {
                        let seeded = pick_ai_dj_seed(track_ids, time_seed());
                        let fallback = seeded.clone();
                        act.call("ai_dj_build_queue", json!({ "trackIds": seeded }), move |player: &mut Player, ai_res, act| {
                            if player.library.play_generation != generation {
                                return;
                            }
                            let chosen = match ai_res {
                                Ok(Value::Array(arr)) if !arr.is_empty() => arr
                                    .into_iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect(),
                                _ => fallback,
                            };
                            player.load_queue(chosen, 0, true, act);
                        });
                    } else {
                        player.load_queue(track_ids, 0, true, act);
                    }
                }
                Ok(_) => {
                    player.library.loading_playlist_id = None;
                    act.toast("В плейлисте пока нет скачанных треков");
                }
                Err(err) => {
                    player.library.loading_playlist_id = None;
                    act.error(format!("Плейлист: {err}"));
                }
            }
            act.redraw();
        });
    }

    pub fn load_queue(&mut self, track_ids: Vec<String>, start_index: usize, close_after: bool, act: &mut Act<'_>) {
        if track_ids.is_empty() {
            self.library.loading_playlist_id = None;
            return;
        }
        let req = self.playback.status_request();
        act.call("player_load_queue", json!({ "trackIds": track_ids, "startIndex": start_index }), move |player: &mut Player, result, act| {
            player.library.loading_playlist_id = None;
            match result {
                Ok(state) => {
                    let now = Instant::now();
                    let prev = player.playback.track_id().map(str::to_string);
                    if player.playback.status_reply(req, &state, now) {
                        player.after_playback_update(prev.as_deref(), now, act);
                    }
                    if close_after {
                        player.close_overlay(act);
                    }
                }
                Err(err) => {
                    act.error(format!("Плейлист: {err}"));
                }
            }
            act.redraw();
        });
    }
}

impl Widget for Player {
    fn sync(&mut self, record: &Value) {
        if let Some(shuffle) = record.get("autoShuffle").and_then(Value::as_bool) {
            self.auto_shuffle = shuffle;
        }
        if let Some(ai_dj) = record.get("aiDj").and_then(Value::as_bool) {
            self.ai_dj_pref = ai_dj;
        }
        self.chrome = match record["widgetVariant"].as_str() {
            Some("disc") => PlayerChrome::Disc,
            Some("card") => PlayerChrome::Card,
            _ => PlayerChrome::Bare,
        };
    }

    fn clear_chrome(&self) -> Option<bool> {
        Some(self.chrome == PlayerChrome::Bare)
    }

    fn card_radius(&self, _theme: &unidtk_shell::widget::Theme, tile: Placement) -> Option<f32> {
        (self.chrome == PlayerChrome::Disc).then(|| tile.w.min(tile.h) / 2.0)
    }

    fn on_connected(&mut self, act: &mut Act<'_>) {
        self.playback.new_epoch();
        self.covers.reset_epoch();
        self.library.queue.new_connection();
        if self.popup == Some(ActivePopup::Library) {
            self.library.fetch_sync_tasks(act);
        }
        self.fetch_status(act);
        if self.ai_dj_pref && !self.ai_dj_restored {
            self.ai_dj_restored = true;
            act.call("toggle_ai_dj", json!({ "enabled": true }), |player: &mut Player, result, act| {
                if let Err(err) = result {
                    player.ai_dj_pref = false;
                    act.save(json!({ "aiDj": false }));
                    act.error(format!("AI DJ: {err}"));
                    act.redraw();
                } else {
                    player.settings.refresh_status(act);
                }
            });
        }
    }

    fn on_gap(&mut self, event: &str, act: &mut Act<'_>) {
        match event {
            "player-state" => self.fetch_status(act),
            "sync-tasks" if self.popup == Some(ActivePopup::Library) && self.library.add_view => {
                self.library.fetch_sync_tasks(act);
            }
            "ai-dj-progress" | "ai-dj-model" => self.settings.refresh_status(act),
            _ => {}
        }
    }

    fn on_event(&mut self, name: &str, payload: &Value, snapshot: bool, act: &mut Act<'_>) {
        let now = Instant::now();
        match name {
            "audio-bands" => {
                if !snapshot {
                    self.apply_audio_bands(payload, now);
                }
            }
            "player-state" => {
                if snapshot {
                    // Replay has no capture timestamp; ask the kernel for a fresh status instead.
                    self.fetch_status(act);
                    return;
                }
                let prev = self.playback.track_id().map(str::to_string);
                if self.playback.event(payload, false, now) {
                    self.after_playback_update(prev.as_deref(), now, act);
                    act.redraw();
                }
            }
            "sync-tasks" => {
                if let Some(arr) = payload.as_array() {
                    self.library.receive_sync_tasks(arr, self.popup == Some(ActivePopup::Library), act);
                }
            }
            "ai-dj-progress" => {
                self.settings.on_progress_event(payload, now);
                if self.popup == Some(ActivePopup::Settings) || self.ai_dj_badge_active() {
                    act.redraw();
                }
            }
            "ai-dj-model" => {
                self.settings.on_model_event(payload, act);
                if self.popup == Some(ActivePopup::Settings) {
                    act.redraw();
                }
            }
            _ => {}
        }
    }

    fn content(&self, v: &View<'_>) -> Option<El> {
        Some(card::content(self, v))
    }

    fn tile_decor(&self, v: &View<'_>) -> Option<El> {
        Some(card::tile_decor(self, v))
    }

    fn overlay(&self, v: &View<'_>) -> Option<El> {
        match self.popup? {
            ActivePopup::Library => Some(library::view(self, v)),
            ActivePopup::Settings => Some(settings::view(self, v)),
        }
    }

    fn overlay_popup(&self, v: &View<'_>) -> Option<El> {
        if self.popup == Some(ActivePopup::Library) {
            library::context_menu_popup(self, v)
        } else {
            None
        }
    }

    fn overlay_closed(&mut self, act: &mut Act<'_>) {
        self.popup = None;
        self.library.reset_on_closed(act);
        self.graph.reset_on_overlay_closed();
    }

    fn wheel(&mut self, notches: i32, _touchpad: bool, act: &mut Act<'_>) -> bool {
        if notches == 0 {
            return false;
        }
        let next = nudge_volume(self.playback.volume(), notches as f64 * 5.0);
        self.playback.set_optimistic_volume(next as f64);
        self.volume_toast = Some((next, Instant::now() + Duration::from_millis(VOLUME_TOAST_MS)));
        act.send("player_set_volume", json!({ "volume": next }));
        true
    }

    fn overlay_wheel(&mut self, x: f32, y: f32, delta: f32, _touchpad: bool, _act: &mut Act<'_>) -> bool {
        match self.popup {
            Some(ActivePopup::Library) => {
                if self.library.context_menu.is_some() {
                    return false;
                }
                self.library.scroll_by(delta, y, POPUP_SIZE.1)
            }
            Some(ActivePopup::Settings) if self.graph.open => {
                // Graph canvas starts below header (48) + top pad (6) + mode bar (44) + panel pad (10) + status bar (22) + margin (6) = ~136 px, left inset ~22 px.
                let canvas_x = (x - 22.0).clamp(0.0, GRAPH_POPUP_SIZE.0);
                let canvas_y = (y - 136.0).clamp(0.0, graph::GRAPH_CANVAS_H);
                self.graph.zoom_at(canvas_x, canvas_y, delta)
            }
            _ => false,
        }
    }

    fn escape(&mut self, act: &mut Act<'_>) -> bool {
        if self.library.context_menu.is_some() {
            self.library.dismiss_context_menu(act);
            act.redraw();
            return true;
        }
        if self.library.finish_rename(false, act) {
            act.redraw();
            return true;
        }
        if self.popup == Some(ActivePopup::Library) && self.library.add_view {
            self.library.close_add_view(act);
            act.redraw();
            return true;
        }
        if self.popup == Some(ActivePopup::Settings) && self.graph.open {
            self.graph.close_view();
            act.resize_overlay(POPUP_SIZE);
            act.redraw();
            return true;
        }
        false
    }

    fn outside(&mut self, act: &mut Act<'_>) -> bool {
        if self.library.context_menu.is_some() {
            self.library.dismiss_context_menu(act);
            act.redraw();
            return true;
        }
        false
    }

    fn wake(&self, _now: &LocalTime) -> Option<f64> {
        let now = Instant::now();
        let mut soonest: Option<f64> = None;
        let mut consider = |secs: f64| {
            let secs = secs.max(0.016);
            soonest = Some(match soonest {
                Some(cur) => cur.min(secs),
                None => secs,
            });
        };

        if let Some((_, until)) = self.volume_toast {
            consider(until.saturating_duration_since(now).as_secs_f64());
        }
        if let Some((_, until)) = self.zone_flash {
            consider(until.saturating_duration_since(now).as_secs_f64());
        }
        if let Some(secs) = self.settings.wake_in(now) {
            consider(secs);
        }
        if self.graph.is_computing() {
            consider(GRAPH_POLL.as_secs_f64());
        }
        let bands_live = self.last_bands.is_some_and(|(_, at)| {
            now.saturating_duration_since(at).as_secs_f64() * 1000.0 < logic::BANDS_HOLD_MS
        });
        if self.playback.playing() || bands_live || self.arc_energy > 0.0 {
            let elapsed = now.saturating_duration_since(self.last_arc_step).as_secs_f64();
            consider((ARC_FRAME_MS / 1000.0 - elapsed).max(0.016));
        }
        if self.playback.playing() && self.playback.effective_duration() > 0.0 {
            let elapsed = now.saturating_duration_since(self.last_ring_tick).as_secs_f64();
            consider((RING_TICK.as_secs_f64() - elapsed).max(0.016));
        }
        soonest
    }

    fn tick(&mut self, _now: &LocalTime, act: &mut Act<'_>) -> bool {
        let now = Instant::now();
        let mut redraw = false;

        if let Some((_, until)) = self.volume_toast {
            if now >= until {
                self.volume_toast = None;
                redraw = true;
            }
        }
        if let Some((_, until)) = self.zone_flash {
            if now >= until {
                self.zone_flash = None;
                redraw = true;
            }
        }
        if self.settings.tick(now) {
            redraw = true;
        }
        if self.graph.poll_worker() {
            redraw = true;
        }

        // Update progress ring directly via Live<[f32; 2]> (no view rebuild).
        if self.playback.playing() && now.saturating_duration_since(self.last_ring_tick) >= RING_TICK {
            self.last_ring_tick = now;
            self.update_ring_live(now);
            // Light periodic drift check while actively playing.
            if now.saturating_duration_since(self.last_status_sync) >= STATUS_RESYNC {
                self.fetch_status(act);
            }
        }

        // Decay/fallback arcs directly via Live<f32> (no view rebuild).
        let bands_live = self.last_bands.is_some_and(|(_, at)| {
            now.saturating_duration_since(at).as_secs_f64() * 1000.0 < logic::BANDS_HOLD_MS
        });
        if (self.playback.playing() || bands_live || self.arc_energy > 0.0)
            && now.saturating_duration_since(self.last_arc_step).as_secs_f64() * 1000.0 >= ARC_FRAME_MS * 0.9
        {
            self.step_arcs(now);
        }

        redraw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn silent_audio_bands_while_stopped_do_not_hold_wake() {
        let mut player = Player::new();
        let local = LocalTime::now();
        let t0 = Instant::now();
        assert!(player.wake(&local).is_none());

        // Active audio sample wakes the decay/step schedule.
        player.apply_audio_bands(&json!({ "bass": 0.6, "mid": 0.5, "treble": 0.4 }), t0 + Duration::from_millis(50));
        assert!(player.last_bands.is_some());
        assert!(player.wake(&local).is_some());

        // Silent end-of-stream frame while stopped clears the 900 ms hold immediately.
        player.apply_audio_bands(&json!({ "bass": 0.0, "mid": 0.0, "treble": 0.0 }), t0 + Duration::from_millis(100));
        assert!(player.last_bands.is_none());
        // After stepping decay to rest, wake returns None.
        let mut t = t0 + Duration::from_millis(140);
        for _ in 0..40 {
            player.step_arcs(t);
            t += Duration::from_millis(33);
        }
        assert_eq!(player.arc_energy, 0.0);
        assert!(player.wake(&local).is_none());
    }
}
