//! MP3 player's settings pane in the central shell menu (`r[shell.widget-contract]`):
//! playback mode (`Обычный` / `Перемешать` / `AI DJ`) and AI DJ status, indexing, and
//! on-demand model download. The desk player keeps its own settings popup and graph; both
//! write through the same kernel commands and stay in sync.

use std::time::Duration;

use rune::el::{col, el, row, text, El};
use serde_json::{json, Value};
use unidtk_shell::controls::{self, ButtonKind};
use unidtk_shell::settings::{Act, Settings, View};

use crate::settings::{ModelUiState, PlayMode, SettingsState};

const ANALYZE_WAIT: Duration = Duration::from_secs(3600);
const MODE_OPTIONS: [(&str, &str); 3] = [
    ("normal", "Обычный"),
    ("shuffle", "Перемешать"),
    ("ai-dj", "AI DJ"),
];

pub(super) fn make() -> Box<dyn Settings> {
    Box::new(PlayerMenuPane::default())
}

#[derive(Default, PartialEq, Eq)]
enum Load {
    #[default]
    Loading,
    Failed,
    Ready,
}

#[derive(Default)]
struct PlayerMenuPane {
    load: Load,
    auto_shuffle: bool,
    ai_dj: bool,
    ai: SettingsState,
    refreshing: bool,
    action_note: Option<String>,
}

fn mode_key(mode: PlayMode) -> &'static str {
    match mode {
        PlayMode::Normal => "normal",
        PlayMode::Shuffle => "shuffle",
        PlayMode::AiDj => "ai-dj",
    }
}

fn parse_mode(key: &str) -> PlayMode {
    match key {
        "shuffle" => PlayMode::Shuffle,
        "ai-dj" => PlayMode::AiDj,
        _ => PlayMode::Normal,
    }
}

fn read_mode_flags(layout_reply: &Value) -> (bool, bool) {
    let settings = &layout_reply["config"]["settings"]["mp3-player"];
    let pos = &layout_reply["config"]["positions"]["mp3-player"];
    let flag = |key: &str| {
        settings
            .get(key)
            .and_then(Value::as_bool)
            .or_else(|| pos.get(key).and_then(Value::as_bool))
            .unwrap_or(false)
    };
    (flag("autoShuffle"), flag("aiDj"))
}

impl PlayerMenuPane {
    fn refresh_status(&mut self, act: &mut Act) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        act.call("ai_dj_status", json!({}), |pane: &mut Self, result, act| {
            pane.refreshing = false;
            match result {
                Ok(status) => pane.ai.apply_status(&status),
                Err(err) => act.error(format!("AI DJ: {err}")),
            }
        });
    }

    fn select_mode(&mut self, key: &str, act: &mut Act) {
        if self.load != Load::Ready || self.ai.mode_switching {
            return;
        }
        let next = parse_mode(key);
        let (want_shuffle, want_ai_dj) = next.flags();
        if self.auto_shuffle == want_shuffle && self.ai_dj == want_ai_dj {
            return;
        }
        let prev = (self.auto_shuffle, self.ai_dj);
        self.auto_shuffle = want_shuffle;
        self.ai_dj = want_ai_dj;
        self.ai.mode_switching = true;

        act.call(
            "toggle_ai_dj",
            json!({ "enabled": want_ai_dj }),
            move |pane: &mut Self, result, act| {
                if let Err(err) = result {
                    pane.auto_shuffle = prev.0;
                    pane.ai_dj = prev.1;
                    pane.ai.mode_switching = false;
                    act.error(format!("Режим воспроизведения: {err}"));
                    return;
                }
                act.call(
                    "desk_apply",
                    json!({ "ops": [{ "op": "settings", "id": "mp3-player", "autoShuffle": want_shuffle, "aiDj": want_ai_dj }] }),
                    move |pane: &mut Self, save_res, act| {
                        pane.ai.mode_switching = false;
                        if let Err(err) = save_res {
                            pane.auto_shuffle = prev.0;
                            pane.ai_dj = prev.1;
                            act.error(format!("Не удалось сохранить режим: {err}"));
                        }
                    },
                );
            },
        );
    }

    fn trigger_action(&mut self, act: &mut Act) {
        let (_, disabled) = self.ai.action_button_spec();
        if disabled {
            return;
        }
        if matches!(self.ai.model_state, ModelUiState::Offer | ModelUiState::Error) {
            self.ai.model_state = ModelUiState::Downloading;
            self.ai.model_error = None;
            self.action_note = Some("Скачивание модели…".into());
            act.call("ai_dj_model_download", json!({}), |pane: &mut Self, result, act| {
                match result {
                    Ok(outcome) => {
                        if outcome["result"].as_str() == Some("already_present") {
                            pane.ai.model_state = ModelUiState::Hidden;
                            pane.action_note = Some("Модель уже скачана".into());
                            pane.refresh_status(act);
                        } else {
                            pane.ai.model_state = ModelUiState::Downloading;
                            pane.action_note = Some("Модель скачивается в фоне".into());
                        }
                    }
                    Err(err) => {
                        pane.ai.model_state = ModelUiState::Error;
                        pane.ai.model_error = Some(err.clone());
                        pane.action_note = None;
                        act.error(format!("Модель AI DJ: {err}"));
                    }
                }
            });
            return;
        }

        let is_reanalyze = self.ai.reachable_count > 0 && self.ai.analyzed_count >= self.ai.reachable_count;
        self.ai.is_analyzing = true;
        self.ai.retry_analysis_label = false;
        self.action_note = Some(if is_reanalyze {
            "Повторный анализ библиотеки…".into()
        } else {
            "Индексация библиотеки…".into()
        });
        let cmd = if is_reanalyze { "reanalyze_tracks" } else { "analyze_tracks" };
        act.call_within(cmd, json!({}), ANALYZE_WAIT, |pane: &mut Self, result, act| {
            pane.ai.is_analyzing = false;
            match result {
                Ok(val) => {
                    let count = val.as_u64().unwrap_or(0);
                    pane.action_note = Some(format!("Готово (треков: {count})"));
                    pane.refresh_status(act);
                }
                Err(err) => {
                    pane.ai.retry_analysis_label = true;
                    pane.action_note = None;
                    act.error(format!("Индексация: {err}"));
                }
            }
        });
    }
}

impl Settings for PlayerMenuPane {
    fn load(&mut self, act: &mut Act) {
        self.load = Load::Loading;
        self.action_note = None;
        act.call("desk_layout_get", json!({}), |pane: &mut Self, result, _| {
            pane.load = match result {
                Ok(reply) => {
                    let (shuffle, ai_dj) = read_mode_flags(&reply);
                    pane.auto_shuffle = shuffle;
                    pane.ai_dj = ai_dj;
                    Load::Ready
                }
                Err(_) => Load::Failed,
            };
        });
        act.call("ai_dj_status", json!({}), |pane: &mut Self, result, _| {
            if let Ok(status) = result {
                pane.ai.apply_status(&status);
            }
        });
    }

    fn pane(&self, view: &View<'_>) -> El {
        let look = view.look;
        match self.load {
            Load::Loading => el().px(4.0).py(16.0).child(
                text("Загрузка…")
                    .font(look.font(13.0, 400.0))
                    .color(look.fg.alpha(0.78)),
            ),
            Load::Failed => col()
                .px(4.0)
                .py(16.0)
                .gap(10.0)
                .child(
                    text("Не удалось загрузить настройки плеера.")
                        .font(look.font(13.0, 400.0))
                        .color(look.status_error)
                        .wrap(),
                )
                .child(row().child(controls::button(
                    look,
                    "hit:mp3-settings-retry".into(),
                    "Повторить",
                    ButtonKind::Normal,
                    view.on(Self::load),
                ))),
            Load::Ready => {
                let current_mode = mode_key(PlayMode::from_flags(self.auto_shuffle, self.ai_dj));
                let mode_pills = controls::pills(
                    look,
                    "hit:mp3-menu-mode",
                    &MODE_OPTIONS,
                    current_mode,
                    view.on_value(Self::select_mode),
                );
                let count_text = if self.ai.reachable_count > 0 {
                    format!("Готово: {} / {}", self.ai.analyzed_count, self.ai.reachable_count)
                } else {
                    "Треков в библиотеке: 0".to_string()
                };
                let (action_label, action_disabled) = self.ai.action_button_spec();
                let mut action_btn = controls::button(
                    look,
                    "hit:mp3-menu-ai-action".into(),
                    action_label,
                    ButtonKind::Primary,
                    view.on(Self::trigger_action),
                );
                if action_disabled {
                    action_btn = action_btn.opacity(0.5).disabled(true);
                }

                let mut ai_box = col()
                    .w_full()
                    .gap(8.0)
                    .px(10.0)
                    .py(10.0)
                    .radius(12.0)
                    .fill(look.well.alpha(0.18))
                    .child(
                        row()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                text(count_text)
                                    .font(look.font(12.0, 500.0))
                                    .color(look.fg)
                                    .single_line(),
                            )
                            .child(controls::small_button(
                                look,
                                "hit:mp3-menu-ai-refresh".into(),
                                if self.refreshing { "…" } else { "Обновить" },
                                ButtonKind::Normal,
                                view.on(Self::refresh_status),
                            )),
                    )
                    .child(row().child(action_btn));

                if let Some(note) = &self.action_note {
                    ai_box = ai_box.child(
                        text(note.clone())
                            .font(look.font(12.0, 400.0))
                            .color(look.fg.alpha(0.75))
                            .wrap(),
                    );
                }
                if let Some(err) = &self.ai.model_error {
                    ai_box = ai_box.child(
                        text(err.clone())
                            .font(look.font(12.0, 400.0))
                            .color(look.status_error)
                            .wrap(),
                    );
                }

                col()
                    .w_full()
                    .child(controls::heading(look, "Плеер"))
                    .child(
                        col()
                            .w_full()
                            .gap(8.0)
                            .py(6.0)
                            .child(controls::field_label(look, "Режим воспроизведения", ""))
                            .child(mode_pills),
                    )
                    .child(controls::heading(look, "AI DJ"))
                    .child(ai_box)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_mode_flags_prefers_settings_and_falls_back_to_positions() {
        assert_eq!(
            read_mode_flags(&json!({
                "config": {
                    "settings": { "mp3-player": { "autoShuffle": false, "aiDj": true } },
                    "positions": { "mp3-player": { "autoShuffle": true, "aiDj": false } }
                }
            })),
            (false, true)
        );
        assert_eq!(
            read_mode_flags(&json!({
                "config": {
                    "positions": { "mp3-player": { "autoShuffle": true } }
                }
            })),
            (true, false)
        );
        assert_eq!(read_mode_flags(&json!({})), (false, false));
    }
}
