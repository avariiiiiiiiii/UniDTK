//! Micrographics settings pane in the central shell menu (`r[shell.widget-contract]`):
//! composition style (`Механика` / `Контуры` / `Символы`), scale slider (`55%–300%`),
//! live Windows geolocation status, and explicit permission request (`weather_location_request`).

use rune::el::{col, el, row, text, El};
use serde_json::{json, Value};
use unidtk_mod_micrographics::WeatherSnapshot;
use unidtk_shell::controls::{self, ButtonKind};
use unidtk_shell::settings::{Act, Settings, View};

use crate::composition::{Style, SCALE_MAX, SCALE_MIN};

const STYLE_OPTIONS: [(&str, &str); 3] = [
    ("mechanical", "Механика"),
    ("outline", "Контуры"),
    ("symbols", "Символы"),
];

pub(super) fn make() -> Box<dyn Settings> {
    Box::new(MicrographicsSettings::default())
}

#[derive(Default, PartialEq, Eq)]
enum Load {
    #[default]
    Loading,
    Failed,
    Ready,
}

#[derive(Default)]
struct MicrographicsSettings {
    load: Load,
    style: Option<Style>,
    scale: f32,
    weather: Option<WeatherSnapshot>,
    weather_err: Option<String>,
    refreshing: bool,
    requesting_location: bool,
    saving: bool,
}

fn read_settings(layout_reply: &Value) -> (Style, f32) {
    let pos = &layout_reply["config"]["positions"]["micrographics"];
    let style = Style::parse(pos.get("mgStyle").and_then(Value::as_str));
    let scale = pos
        .get("mgScale")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| (n as f32).clamp(SCALE_MIN, SCALE_MAX))
        .unwrap_or(1.0);
    (style, scale)
}

fn location_summary(weather: Option<&WeatherSnapshot>, err: Option<&str>) -> (String, bool) {
    let Some(w) = weather else {
        return match err {
            Some(_) => ("Ожидание первого снимка погоды".into(), false),
            None => ("Загрузка статуса…".into(), false),
        };
    };
    let status = match w.location_status.as_str() {
        "available" => {
            let method = match w.location_method.as_deref() {
                Some("wifi") => "Wi-Fi",
                Some("satellite") => "GPS",
                Some("cellular") => "сотовая сеть",
                Some("ip") => "по сети",
                Some("coarse") => "приблизительно",
                Some("default") => "задано в Windows",
                _ => "Windows",
            };
            if w.location.is_empty() {
                format!("Разрешена ({method})")
            } else {
                format!("Разрешена · {} ({method})", w.location)
            }
        }
        "retrying" => "Разрешена · уточнение места…".into(),
        "requesting" => "Запрос разрешения Windows…".into(),
        "permission-required" => "Требуется разрешение геолокации Windows".into(),
        "denied" => "Геолокация отключена в Windows".into(),
        "unavailable" => "Местоположение недоступно".into(),
        other => format!("Статус: {other}"),
    };
    let needs_action = !matches!(w.location_status.as_str(), "available" | "retrying");
    (status, needs_action)
}

impl MicrographicsSettings {
    fn refresh_weather(&mut self, act: &mut Act) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        act.call("weather_current", json!({}), |pane: &mut Self, result, _| {
            pane.refreshing = false;
            match result {
                Ok(val) => match serde_json::from_value::<WeatherSnapshot>(val) {
                    Ok(snap) => {
                        pane.weather = Some(snap);
                        pane.weather_err = None;
                    }
                    Err(e) => pane.weather_err = Some(e.to_string()),
                },
                Err(e) => pane.weather_err = Some(e),
            }
        });
    }

    fn select_style(&mut self, raw: &str, act: &mut Act) {
        let next = Style::parse(Some(raw));
        if self.style == Some(next) || self.saving {
            return;
        }
        let prev = self.style;
        self.style = Some(next);
        self.saving = true;
        act.call(
            "desk_apply",
            json!({ "ops": [{ "op": "settings", "id": "micrographics", "mgStyle": next.as_str() }] }),
            move |pane: &mut Self, result, act| {
                pane.saving = false;
                if let Err(err) = result {
                    pane.style = prev;
                    act.error(format!("Стиль микрографики: {err}"));
                }
            },
        );
    }

    fn preview_scale(&mut self, value: f32) {
        self.scale = value.clamp(SCALE_MIN, SCALE_MAX);
    }

    fn commit_scale(&mut self, act: &mut Act) {
        let scale = ((self.scale.clamp(SCALE_MIN, SCALE_MAX) as f64) * 100.0).round() / 100.0;
        self.scale = scale as f32;
        act.call(
            "desk_apply",
            json!({ "ops": [{ "op": "settings", "id": "micrographics", "mgScale": scale }] }),
            |_: &mut Self, result, act| {
                if let Err(err) = result {
                    act.error(format!("Масштаб микрографики: {err}"));
                }
            },
        );
    }

    fn request_location(&mut self, act: &mut Act) {
        if self.requesting_location {
            return;
        }
        self.requesting_location = true;
        act.call("weather_location_request", json!({}), |pane: &mut Self, result, act| {
            pane.requesting_location = false;
            match result {
                Ok(_) => {
                    act.toast("Запрос геолокации Windows отправлен");
                    pane.refresh_weather(act);
                }
                Err(err) => act.error(format!("Геолокация: {err}")),
            }
        });
    }
}

impl Settings for MicrographicsSettings {
    fn load(&mut self, act: &mut Act) {
        self.load = Load::Loading;
        self.scale = 1.0;
        act.call("desk_layout_get", json!({}), |pane: &mut Self, result, _| {
            pane.load = match result {
                Ok(reply) => {
                    let (style, scale) = read_settings(&reply);
                    pane.style = Some(style);
                    pane.scale = scale;
                    Load::Ready
                }
                Err(_) => Load::Failed,
            };
        });
        self.refresh_weather(act);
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
                    text("Не удалось загрузить настройки микрографики.")
                        .font(look.font(13.0, 400.0))
                        .color(look.status_error)
                        .wrap(),
                )
                .child(row().child(controls::button(
                    look,
                    "hit:mg-settings-retry".into(),
                    "Повторить",
                    ButtonKind::Normal,
                    view.on(Self::load),
                ))),
            Load::Ready => {
                let current_style = self.style.unwrap_or(Style::Mechanical).as_str();
                let style_pills = controls::pills(
                    look,
                    "hit:mg-menu-style",
                    &STYLE_OPTIONS,
                    current_style,
                    view.on_value(Self::select_style),
                );
                let scale_pct = format!("{}%", (self.scale * 100.0).round() as i64);
                let scale_slider = controls::slider(
                    look,
                    "hit:mg-menu-scale".into(),
                    self.scale,
                    (SCALE_MIN, SCALE_MAX, 0.05),
                    view.on_number(|pane: &mut Self, value, _| pane.preview_scale(value)),
                    view.on(Self::commit_scale),
                );
                let (loc_text, needs_action) = location_summary(self.weather.as_ref(), self.weather_err.as_deref());
                let loc_busy = self.requesting_location
                    || self.weather.as_ref().is_some_and(|w| w.location_status == "requesting");
                let mut loc_btn = controls::button(
                    look,
                    "hit:mg-menu-location".into(),
                    if loc_busy { "Определяю…" } else { "Определить место" },
                    if needs_action { ButtonKind::Primary } else { ButtonKind::Normal },
                    view.on(Self::request_location),
                );
                if loc_busy {
                    loc_btn = loc_btn.opacity(0.55).disabled(true);
                }

                let geo_box = col()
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
                            .gap(8.0)
                            .child(
                                el().grow(1.0).min_w(0.0).child(
                                    text(loc_text)
                                        .font(look.font(12.0, 500.0))
                                        .color(look.fg)
                                        .wrap(),
                                ),
                            )
                            .child(controls::small_button(
                                look,
                                "hit:mg-menu-refresh".into(),
                                if self.refreshing { "…" } else { "Обновить" },
                                ButtonKind::Normal,
                                view.on(Self::refresh_weather),
                            )),
                    )
                    .child(row().child(loc_btn));

                col()
                    .w_full()
                    .child(controls::heading(look, "Композиция"))
                    .child(
                        col()
                            .w_full()
                            .gap(8.0)
                            .py(6.0)
                            .child(controls::field_label(look, "Стиль", ""))
                            .child(style_pills),
                    )
                    .child(
                        col()
                            .w_full()
                            .gap(6.0)
                            .pt(10.0)
                            .pb(6.0)
                            .child(controls::field_label(look, "Масштаб", &scale_pct))
                            .child(scale_slider),
                    )
                    .child(controls::heading(look, "Геолокация"))
                    .child(geo_box)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_settings_clamps_scale_and_defaults_style() {
        assert_eq!(read_settings(&json!({})), (Style::Mechanical, 1.0));
        assert_eq!(
            read_settings(&json!({ "config": { "positions": { "micrographics": { "mgStyle": "outline", "mgScale": 1.25 } } } })),
            (Style::Outline, 1.25)
        );
        assert_eq!(
            read_settings(&json!({ "config": { "positions": { "micrographics": { "mgStyle": "bad", "mgScale": 99.0 } } } })),
            (Style::Mechanical, SCALE_MAX)
        );
        assert_eq!(
            read_settings(&json!({ "config": { "positions": { "micrographics": { "mgScale": 0.1 } } } })),
            (Style::Mechanical, SCALE_MIN)
        );
    }
}
