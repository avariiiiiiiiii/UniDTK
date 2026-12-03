//! Clock's settings pane in the native menu (`r[shell.widget-contract]`): chooses one of
//! the ten clock faces directly from the menu instead of stepping through them in
//! arrange mode. Reads and writes `positions.clock.version` via `desk_layout_get` and
//! `desk_apply`, so the desk tile updates immediately on selection.

use rune::el::{col, el, row, text, El};
use serde_json::{json, Value};
use unidtk_shell::controls::{self, ButtonKind};
use unidtk_shell::settings::{Act, Settings, View};

const FACE_OPTIONS: [(&str, &str); 10] = [
    ("digital", "Цифровые"),
    ("gooey", "Жидкие"),
    ("digital-stacked", "Две строки"),
    ("digital-vertical", "Вертикальные"),
    ("analogue", "Аналоговые"),
    ("analogue-bezel", "Безель"),
    ("analogue-cmf", "CMF"),
    ("rings", "Кольца"),
    ("minimal-lines", "Линии"),
    ("grid-second", "Сетка"),
];

pub(super) fn make() -> Box<dyn Settings> {
    Box::new(ClockPane::default())
}

#[derive(Default, PartialEq, Eq)]
enum Load {
    #[default]
    Loading,
    Failed,
    Ready,
}

#[derive(Default)]
struct ClockPane {
    load: Load,
    face: String,
    saving: bool,
}

impl ClockPane {
    fn select_face(&mut self, value: &str, act: &mut Act) {
        if self.load != Load::Ready || self.saving || self.face == value {
            return;
        }
        let prev = self.face.clone();
        let next = value.to_string();
        self.face = next.clone();
        self.saving = true;
        act.call(
            "desk_apply",
            json!({ "ops": [{ "op": "position", "id": "clock", "version": next }] }),
            move |pane: &mut Self, result, act| {
                pane.saving = false;
                if let Err(error) = result {
                    pane.face = prev;
                    act.error(format!("Циферблат не сохранён: {error}"));
                }
            },
        );
    }
}

fn read_face(reply: &Value) -> String {
    reply["config"]["positions"]["clock"]["version"]
        .as_str()
        .filter(|s| FACE_OPTIONS.iter().any(|(id, _)| id == s))
        .unwrap_or("digital")
        .to_string()
}

impl Settings for ClockPane {
    fn load(&mut self, act: &mut Act) {
        self.load = Load::Loading;
        act.call("desk_layout_get", json!({}), |pane: &mut Self, result, _| {
            pane.load = match result {
                Ok(reply) => {
                    pane.face = read_face(&reply);
                    Load::Ready
                }
                Err(_) => Load::Failed,
            };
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
                    text("Не удалось загрузить настройки часов.")
                        .font(look.font(13.0, 400.0))
                        .color(look.status_error)
                        .wrap(),
                )
                .child(row().child(controls::button(
                    look,
                    "hit:clock-settings-retry".into(),
                    "Повторить",
                    ButtonKind::Normal,
                    view.on(Self::load),
                ))),
            Load::Ready => {
                let pills = controls::pills(
                    look,
                    "hit:clock-face-opt",
                    &FACE_OPTIONS,
                    &self.face,
                    view.on_value(Self::select_face),
                );
                col()
                    .w_full()
                    .child(controls::heading(look, "Часы"))
                    .child(
                        col()
                            .w_full()
                            .gap(8.0)
                            .py(6.0)
                            .child(controls::field_label(look, "Циферблат", ""))
                            .child(pills),
                    )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_options_cover_every_clock_face() {
        assert_eq!(FACE_OPTIONS.len(), crate::FACES.len());
        for (id, _) in FACE_OPTIONS {
            assert!(crate::FACES.contains(&id), "unknown face {id}");
        }
    }

    #[test]
    fn read_face_uses_saved_version_or_falls_back_to_digital() {
        assert_eq!(
            read_face(&json!({ "config": { "positions": { "clock": { "version": "rings" } } } })),
            "rings"
        );
        assert_eq!(
            read_face(&json!({ "config": { "positions": { "clock": { "version": "unknown" } } } })),
            "digital"
        );
        assert_eq!(read_face(&json!({})), "digital");
    }
}
