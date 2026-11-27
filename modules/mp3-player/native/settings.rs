//! MP3 player Settings overlay (`320x330`, expanding to `380x536` when the AI DJ
//! similarity graph is open): playback mode pills with backend-first rollback, AI DJ
//! status/indexing/reanalysis, and on-demand model download (`modules/mp3-player/ui/widget.js`).

use std::time::{Duration, Instant};

use rune::el::{col, el, row, text, El};
use rune::{Color, TextStyle};
use serde_json::{json, Value};
use unidtk_shell::controls::readable_on;
use unidtk_shell::motion::{Token, STANDARD};
use unidtk_shell::widget::{Act, Material, Theme, View};

use crate::graph::{self, GRAPH_POPUP_SIZE};
use crate::library::{popup_shell, POPUP_SIZE};
use crate::Player;

const ANALYZE_WAIT: Duration = Duration::from_secs(3600);
const PROGRESS_HOLD_OK: Duration = Duration::from_millis(2500);
const PROGRESS_HOLD_ERR: Duration = Duration::from_millis(3500);
const MB: f64 = 1024.0 * 1024.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayMode {
    Normal,
    Shuffle,
    AiDj,
}

impl PlayMode {
    pub fn from_flags(auto_shuffle: bool, ai_dj: bool) -> Self {
        if ai_dj {
            Self::AiDj
        } else if auto_shuffle {
            Self::Shuffle
        } else {
            Self::Normal
        }
    }

    pub fn flags(self) -> (bool, bool) {
        match self {
            Self::Normal => (false, false),
            Self::Shuffle => (true, false),
            Self::AiDj => (false, true),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelUiState {
    Checking,
    Hidden,
    Offer,
    Downloading,
    Error,
}

pub struct SettingsState {
    pub track_count: usize,
    pub reachable_count: usize,
    pub analyzed_count: usize,
    pub is_analyzing: bool,
    pub mode_switching: bool,
    pub progress_visible: bool,
    pub progress_track: String,
    pub progress_pct: u8,
    pub progress_hide_at: Option<Instant>,
    pub retry_analysis_label: bool,
    pub model_state: ModelUiState,
    pub model_file: String,
    pub model_bytes_done: u64,
    pub model_bytes_total: u64,
    pub model_error: Option<String>,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            track_count: 0,
            reachable_count: 0,
            analyzed_count: 0,
            is_analyzing: false,
            mode_switching: false,
            progress_visible: false,
            progress_track: String::new(),
            progress_pct: 0,
            progress_hide_at: None,
            retry_analysis_label: false,
            model_state: ModelUiState::Checking,
            model_file: String::new(),
            model_bytes_done: 0,
            model_bytes_total: 0,
            model_error: None,
        }
    }
}

impl SettingsState {
    pub fn refresh_status(&mut self, act: &mut Act<'_>) {
        act.call("ai_dj_status", json!({}), |player: &mut Player, result, act| {
            if let Ok(status) = result {
                player.settings.apply_status(&status);
                act.redraw();
            }
        });
    }

    pub fn apply_status(&mut self, status: &Value) {
        let total = status["track_count"].as_u64().unwrap_or(0) as usize;
        let reachable = status["reachable_count"].as_u64().map(|n| n as usize).unwrap_or(total);
        let analyzed = status["analyzed_count"].as_u64().unwrap_or(0) as usize;
        self.track_count = total;
        self.reachable_count = reachable;
        self.analyzed_count = analyzed;
        self.is_analyzing = status["is_analyzing"].as_bool().unwrap_or(false);

        if self.is_analyzing {
            self.progress_visible = true;
            self.progress_hide_at = None;
            self.retry_analysis_label = false;
            if let Some(track) = status["current_analyzing_track"].as_str().filter(|s| !s.is_empty()) {
                self.progress_track = track.to_string();
            }
            if reachable > 0 {
                self.progress_pct = (((analyzed as f64 / reachable as f64) * 100.0).round() as u8).min(100);
            }
        } else if status["model_present"].as_bool() == Some(false) {
            if status["model_downloading"].as_bool() == Some(true) {
                self.model_state = ModelUiState::Downloading;
                self.model_error = None;
                self.model_bytes_done = status["model_download_bytes_done"].as_u64().unwrap_or(0);
                self.model_bytes_total = status["model_download_bytes_total"].as_u64().unwrap_or(0);
            } else if self.model_state != ModelUiState::Error {
                self.model_state = ModelUiState::Offer;
                self.model_error = None;
                self.model_bytes_done = 0;
                self.model_bytes_total = 0;
            }
        } else {
            self.model_state = ModelUiState::Hidden;
            self.model_error = None;
            self.model_bytes_done = 0;
            self.model_bytes_total = 0;
        }
    }

    pub fn on_progress_event(&mut self, payload: &Value, now: Instant) {
        let current = payload["current"].as_u64().unwrap_or(0) as usize;
        let total = payload["total"].as_u64().unwrap_or(0) as usize;
        let analyzing = payload["is_analyzing"].as_bool().unwrap_or(current < total);
        let interrupted = payload["interrupted"].as_bool().unwrap_or(false);

        self.progress_visible = true;
        self.is_analyzing = analyzing;
        self.retry_analysis_label = false;
        if let Some(track) = payload["track"].as_str().filter(|s| !s.is_empty()) {
            self.progress_track = track.to_string();
        }
        if total > 0 {
            self.progress_pct = (((current as f64 / total as f64) * 100.0).round() as u8).min(100);
            self.analyzed_count = current;
            if self.reachable_count == 0 {
                self.reachable_count = total;
            }
        }
        if !analyzing {
            if interrupted {
                self.progress_track = format!("Остановлено (треков: {current})");
            }
            self.progress_hide_at = Some(now + PROGRESS_HOLD_OK);
        } else {
            self.progress_hide_at = None;
        }
    }

    pub fn on_model_event(&mut self, payload: &Value, act: &mut Act<'_>) {
        let stage = payload["stage"].as_str().unwrap_or_default();
        let bytes_done = payload["bytesDone"].as_u64().unwrap_or(0);
        let bytes_total = payload["bytesTotal"].as_u64().unwrap_or(0);
        match stage {
            "download" => {
                self.model_state = ModelUiState::Downloading;
                self.model_error = None;
                if let Some(file) = payload["fileName"].as_str().filter(|s| !s.is_empty()) {
                    self.model_file = file.to_string();
                }
                self.model_bytes_done = bytes_done;
                self.model_bytes_total = bytes_total;
            }
            "error" => {
                self.model_state = ModelUiState::Error;
                self.model_error = Some(
                    payload["message"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Скачивание модели не удалось")
                        .to_string(),
                );
            }
            "done" => {
                self.model_state = ModelUiState::Hidden;
                self.model_error = None;
                self.model_file.clear();
                self.model_bytes_done = 0;
                self.model_bytes_total = 0;
                self.refresh_status(act);
            }
            _ => {}
        }
    }

    pub fn action_button_spec(&self) -> (&'static str, bool) {
        if self.is_analyzing {
            return ("Анализ…", true);
        }
        match self.model_state {
            ModelUiState::Downloading => ("Скачивание модели…", true),
            ModelUiState::Offer => ("Скачать модель (331 МБ)", false),
            ModelUiState::Error => ("Повторить скачивание", false),
            ModelUiState::Checking | ModelUiState::Hidden => {
                if self.retry_analysis_label {
                    ("Повторить индексацию", false)
                } else if self.reachable_count > 0 && self.analyzed_count >= self.reachable_count {
                    ("Повторный анализ библиотеки", false)
                } else {
                    ("Индексировать библиотеку", false)
                }
            }
        }
    }

    pub fn trigger_action(&mut self, act: &mut Act<'_>) {
        let (_, disabled) = self.action_button_spec();
        if disabled {
            return;
        }
        if matches!(self.model_state, ModelUiState::Offer | ModelUiState::Error) {
            self.model_state = ModelUiState::Downloading;
            self.model_error = None;
            act.call("ai_dj_model_download", json!({}), |player: &mut Player, result, act| {
                match result {
                    Ok(outcome) => {
                        if outcome["result"].as_str() == Some("already_present") {
                            player.settings.model_state = ModelUiState::Hidden;
                            player.settings.refresh_status(act);
                        } else {
                            player.settings.model_state = ModelUiState::Downloading;
                            if let Some(f) = outcome["file"].as_str() {
                                player.settings.model_file = f.to_string();
                            }
                            player.settings.model_bytes_done = outcome["bytesDone"].as_u64().unwrap_or(0);
                            player.settings.model_bytes_total = outcome["bytesTotal"].as_u64().unwrap_or(0);
                        }
                    }
                    Err(err) => {
                        player.settings.model_state = ModelUiState::Error;
                        player.settings.model_error = Some(err);
                    }
                }
                act.redraw();
            });
            return;
        }

        let is_reanalyze = self.reachable_count > 0 && self.analyzed_count >= self.reachable_count;
        self.is_analyzing = true;
        self.retry_analysis_label = false;
        self.progress_visible = true;
        self.progress_hide_at = None;
        self.progress_pct = 0;
        self.progress_track = if is_reanalyze {
            "Повторный анализ библиотеки…".into()
        } else {
            "Сканирование библиотеки…".into()
        };
        let cmd = if is_reanalyze { "reanalyze_tracks" } else { "analyze_tracks" };
        act.call_within(cmd, json!({}), ANALYZE_WAIT, |player: &mut Player, result, act| {
            player.settings.is_analyzing = false;
            let now = Instant::now();
            match result {
                Ok(val) => {
                    let count = val.as_u64().unwrap_or(0);
                    player.settings.progress_track = format!("Готово (треков: {count})");
                    player.settings.progress_pct = 100;
                    player.settings.progress_hide_at = Some(now + PROGRESS_HOLD_OK);
                    player.settings.refresh_status(act);
                }
                Err(err) => {
                    player.settings.progress_track = format!("Ошибка: {err}");
                    player.settings.retry_analysis_label = true;
                    player.settings.progress_hide_at = Some(now + PROGRESS_HOLD_ERR);
                }
            }
            act.redraw();
        });
    }

    pub fn wake_in(&self, now: Instant) -> Option<f64> {
        self.progress_hide_at.map(|until| until.saturating_duration_since(now).as_secs_f64())
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        if let Some(until) = self.progress_hide_at {
            if now >= until {
                self.progress_hide_at = None;
                if !self.is_analyzing {
                    self.progress_visible = false;
                    return true;
                }
            }
        }
        false
    }
}

/// Draws the Settings overlay (`320x330` or `380x536` when graph is expanded).
pub fn view(player: &Player, v: &View<'_>) -> El {
    let theme = v.theme;
    let jelly = theme.material == Material::Jelly;
    let active_mode = PlayMode::from_flags(player.auto_shuffle, player.ai_dj_pref);
    let hover_anim = v.motion.tween(v.motion.duration(Token::Transient), STANDARD);
    let accent_font = TextStyle::new(10.0, 500.0).family(Theme::family(theme.font_display)).tracking(0.4).lh_normal();
    let accent_bold = TextStyle::new(10.0, 600.0).family(Theme::family(theme.font_display)).tracking(0.4).lh_normal();
    let small_accent = TextStyle::new(9.0, 500.0).family(Theme::family(theme.font_display)).lh_normal();

    // 1. Mode selector (3 pills).
    let active_bg = if jelly { v.ink } else { theme.bg_elevated.alpha(0.95) };
    let active_fg = if jelly { readable_on(active_bg, Color::WHITE) } else { theme.scrim };
    let mut mode_bar = row()
        .w_full()
        .padding(3.0)
        .gap(3.0)
        .mb(10.0)
        .radius(12.0)
        .fill(if jelly { Color::WHITE.alpha(0.42) } else { theme.bg_elevated.alpha(0.05) })
        .border(1.0, if jelly { v.ink.alpha(0.12) } else { theme.bg_elevated.alpha(0.08) });

    for (mode, slug, label) in [
        (PlayMode::Normal, "normal", "ОБЫЧНЫЙ"),
        (PlayMode::Shuffle, "shuffle", "ПЕРЕМЕШАТЬ"),
        (PlayMode::AiDj, "ai_dj", "AI DJ"),
    ] {
        let on = active_mode == mode;
        let mut pill = row()
            .key(format!("hit:mp3-mode:{}:{slug}", v.id))
            .grow(1.0)
            .h(28.0)
            .radius(9.0)
            .items_center()
            .justify_center()
            .fill(if on { active_bg } else { Color::TRANSPARENT })
            .child(
                text(label)
                    .font(if on { accent_bold } else { accent_font })
                    .color(if on { active_fg } else { v.ink.alpha(0.6) })
                    .single_line(),
            );
        if on {
            pill = pill.shadow(2.0, 8.0, Color::BLACK.alpha(0.3));
        } else {
            pill = pill
                .hover(if jelly { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.06) })
                .hover_motion(hover_anim, hover_anim);
        }
        if !player.settings.mode_switching {
            pill = pill.on_press_tx(v.on::<Player>(move |p, act| p.select_mode(mode, act)));
        }
        mode_bar = mode_bar.child(pill);
    }

    // 2. AI DJ panel.
    let count_text = if player.settings.reachable_count > 0 {
        format!("Готово: {} / {}", player.settings.analyzed_count, player.settings.reachable_count)
    } else {
        "0 tracks".to_string()
    };
    let graph_open = player.graph.open;
    let graph_btn = row()
        .key(format!("hit:mp3-graph-btn:{}", v.id))
        .px(8.0)
        .py(3.0)
        .radius(6.0)
        .fill(if graph_open {
            if jelly { Color::WHITE.alpha(0.75) } else { theme.bg_elevated.alpha(0.18) }
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if graph_open {
                if jelly { v.ink.alpha(0.4) } else { theme.bg_elevated.alpha(0.4) }
            } else if jelly {
                v.ink.alpha(0.2)
            } else {
                theme.bg_elevated.alpha(0.15)
            },
        )
        .hover(if jelly { Color::WHITE.alpha(0.6) } else { theme.bg_elevated.alpha(0.1) })
        .hover_motion(hover_anim, hover_anim)
        .child(
            text("Граф")
                .font(small_accent)
                .color(if graph_open { v.ink } else { v.ink.alpha(0.65) })
                .single_line(),
        )
        .on_press_tx(v.on::<Player>(|p, act| {
            if p.graph.open {
                p.graph.close_view();
                act.resize_overlay(POPUP_SIZE);
            } else {
                p.graph.request_load(act);
                act.resize_overlay(GRAPH_POPUP_SIZE);
            }
            act.redraw();
        }));

    let status_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .child(text(count_text).font(accent_font).color(v.ink.alpha(0.85)).single_line())
        .child(graph_btn);

    let mut panel = col()
        .w_full()
        .padding(10.0)
        .gap(10.0)
        .radius(14.0)
        .fill(if jelly { Color::WHITE.alpha(0.35) } else { theme.bg_elevated.alpha(0.03) })
        .border(1.0, if jelly { v.ink.alpha(0.12) } else { theme.bg_elevated.alpha(0.08) })
        .child(status_bar);

    if graph_open {
        panel = panel.child(graph::view(&player.graph, player.playback.track_id(), v));
    } else {
        // Action button (index / reanalyze / download model).
        let (btn_label, btn_disabled) = player.settings.action_button_spec();
        let mut action_btn = row()
            .key(format!("hit:mp3-ai-action:{}", v.id))
            .w_full()
            .h(32.0)
            .radius(9.0)
            .items_center()
            .justify_center()
            .fill(if jelly { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.08) })
            .border(1.0, if jelly { v.ink.alpha(0.18) } else { theme.bg_elevated.alpha(0.15) })
            .opacity(if btn_disabled { 0.6 } else { 1.0 })
            .child(text(btn_label).font(accent_font).color(v.ink).single_line());
        if !btn_disabled {
            action_btn = action_btn
                .hover(if jelly { Color::WHITE.alpha(0.75) } else { theme.bg_elevated.alpha(0.14) })
                .press_scale(0.98)
                .hover_motion(hover_anim, hover_anim)
                .on_press_tx(v.on::<Player>(|p, act| {
                    p.settings.trigger_action(act);
                    act.redraw();
                }));
        }
        panel = panel.child(action_btn);

        // Library analysis progress wrap.
        if player.settings.progress_visible {
            let pct = player.settings.progress_pct.min(100);
            let frac = pct as f32 / 100.0;
            panel = panel.child(
                col()
                    .w_full()
                    .padding(8.0)
                    .gap(5.0)
                    .radius(8.0)
                    .fill(if jelly { Color::WHITE.alpha(0.45) } else { theme.scrim.alpha(0.25) })
                    .border(1.0, if jelly { v.ink.alpha(0.1) } else { theme.bg_elevated.alpha(0.06) })
                    .child(
                        row()
                            .w_full()
                            .gap(8.0)
                            .items_center()
                            .justify_between()
                            .child(
                                el().grow(1.0).min_w(0.0).child(
                                    text(player.settings.progress_track.clone())
                                        .font(small_accent)
                                        .color(v.ink.alpha(0.9))
                                        .single_line()
                                        .truncate(),
                                ),
                            )
                            .child(text(format!("{pct}%")).font(small_accent).color(v.ink.alpha(0.6)).single_line()),
                    )
                    .child(
                        el().w_full()
                            .h(4.0)
                            .radius(2.0)
                            .clip_rounded(2.0)
                            .fill(if jelly { v.ink.alpha(0.14) } else { theme.bg_elevated.alpha(0.1) })
                            .child(
                                row()
                                    .w_full()
                                    .h(4.0)
                                    .child(el().grow(frac.max(0.0001)).h(4.0).radius(2.0).fill(if jelly { v.ink } else { theme.bg_elevated }))
                                    .child(el().grow((1.0 - frac).max(0.0001))),
                            ),
                    ),
            );
        }

        // Model download progress / error panel.
        if matches!(player.settings.model_state, ModelUiState::Downloading | ModelUiState::Error) {
            let mut model_box = col()
                .w_full()
                .padding(8.0)
                .gap(5.0)
                .radius(8.0)
                .fill(if jelly { Color::WHITE.alpha(0.45) } else { theme.scrim.alpha(0.25) })
                .border(1.0, if jelly { v.ink.alpha(0.1) } else { theme.bg_elevated.alpha(0.06) });
            if let Some(ref err) = player.settings.model_error {
                let err_font = TextStyle::new(9.5, 400.0).family(Theme::family(theme.font_body)).lh(12.5);
                model_box = model_box.child(text(err.clone()).font(err_font).color(theme.status_error).wrap());
            } else {
                let done = player.settings.model_bytes_done;
                let total = player.settings.model_bytes_total;
                let file_name = if player.settings.model_file.is_empty() { "модель" } else { player.settings.model_file.as_str() };
                let info = if total > 0 {
                    format!("{file_name} · {:.1} / {:.1} МБ", done as f64 / MB, total as f64 / MB)
                } else {
                    file_name.to_string()
                };
                let (pct_label, frac) = if total > 0 {
                    let p = ((done as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u8;
                    (format!("{p}%"), p as f32 / 100.0)
                } else if done > 0 {
                    (format!("{:.1} МБ", done as f64 / MB), 0.0)
                } else {
                    ("0%".to_string(), 0.0)
                };
                model_box = model_box
                    .child(
                        row()
                            .w_full()
                            .gap(8.0)
                            .items_center()
                            .justify_between()
                            .child(el().grow(1.0).min_w(0.0).child(text(info).font(small_accent).color(v.ink.alpha(0.9)).single_line().truncate()))
                            .child(text(pct_label).font(small_accent).color(v.ink.alpha(0.6)).single_line()),
                    )
                    .child(
                        el().w_full()
                            .h(4.0)
                            .radius(2.0)
                            .clip_rounded(2.0)
                            .fill(if jelly { v.ink.alpha(0.14) } else { theme.bg_elevated.alpha(0.1) })
                            .child(
                                row()
                                    .w_full()
                                    .h(4.0)
                                    .child(el().grow(frac.max(0.0001)).h(4.0).radius(2.0).fill(if jelly { v.ink } else { theme.bg_elevated }))
                                    .child(el().grow((1.0 - frac).max(0.0001))),
                            ),
                    );
            }
            panel = panel.child(model_box);
        }
    }

    let body = col().w_full().child(mode_bar).child(panel);
    let pad = if graph_open { [6.0, 12.0, 12.0, 12.0] } else { [8.0, 12.0, 10.0, 12.0] };
    popup_shell(v, "НАСТРОЙКИ", "Параметры воспроизведения", body, pad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_button_reflects_model_and_analysis_state() {
        let mut s = SettingsState::default();
        s.apply_status(&json!({
            "track_count": 10,
            "reachable_count": 10,
            "analyzed_count": 4,
            "is_analyzing": false,
            "model_present": false,
            "model_downloading": false
        }));
        assert_eq!(s.action_button_spec(), ("Скачать модель (331 МБ)", false));

        s.apply_status(&json!({
            "track_count": 10,
            "reachable_count": 10,
            "analyzed_count": 4,
            "is_analyzing": false,
            "model_present": false,
            "model_downloading": true,
            "model_download_bytes_done": 1024,
            "model_download_bytes_total": 4096
        }));
        assert_eq!(s.action_button_spec(), ("Скачивание модели…", true));

        s.apply_status(&json!({
            "track_count": 10,
            "reachable_count": 10,
            "analyzed_count": 10,
            "is_analyzing": false,
            "model_present": true
        }));
        assert_eq!(s.action_button_spec(), ("Повторный анализ библиотеки", false));

        s.apply_status(&json!({
            "track_count": 10,
            "reachable_count": 10,
            "analyzed_count": 3,
            "is_analyzing": true,
            "model_present": true
        }));
        assert_eq!(s.action_button_spec(), ("Анализ…", true));
    }

    #[test]
    fn play_mode_roundtrips_saved_flags() {
        for mode in [PlayMode::Normal, PlayMode::Shuffle, PlayMode::AiDj] {
            let (shuf, ai) = mode.flags();
            assert_eq!(PlayMode::from_flags(shuf, ai), mode);
        }
    }
}
