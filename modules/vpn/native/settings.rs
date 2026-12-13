//! VPN's live section in the native settings menu (`r[shell.widget-contract]`): below the
//! declared fields the menu draws itself (the subscriptions, auto-connect;
//! `r[modules.settings-contract]`), the live connection status and the state of each
//! subscription with the device id this machine sends its provider.

use rune::el::{col, el, row, text, El};
use serde_json::{json, Value};
use unidtk_shell::controls::{self, ButtonKind};
use unidtk_shell::settings::{Act, Settings, View};

pub(super) fn make() -> Box<dyn Settings> {
    Box::new(VpnPane::default())
}

/// How long "Обновить" waits: every subscription is fetched again (15 s each, at once).
const REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(25);

#[derive(Default)]
struct VpnPane {
    connected: Option<bool>,
    /// `vpn_groups`: per subscription its host, its provider's words, its server count and
    /// the device id this machine sends it, so the person can find this device there.
    groups: Vec<Value>,
    refreshing: bool,
}

impl VpnPane {
    fn load_groups(&mut self, act: &mut Act) {
        act.call("vpn_groups", json!({}), |pane: &mut Self, result, _| {
            if let Ok(status) = result {
                pane.groups = status["groups"].as_array().cloned().unwrap_or_default();
            }
        });
    }

    /// "Обновить": every subscription fetched again, then its state read.
    fn refresh(&mut self, act: &mut Act) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        act.call_within("vpn_refresh_servers", json!({}), REFRESH_WAIT, |pane: &mut Self, result, act| {
            pane.refreshing = false;
            if let Err(error) = result {
                act.error(format!("Подписки не обновились: {error}"));
            }
            pane.load_groups(act);
        });
    }
}

impl Settings for VpnPane {
    fn load(&mut self, act: &mut Act) {
        self.connected = None;
        act.call("vpn_status", json!({}), |pane: &mut Self, result, _| {
            pane.connected = result.ok().and_then(|status| status["connected"].as_bool());
        });
        self.load_groups(act);
    }

    fn sibling_changed(&mut self, key: &str, act: &mut Act) {
        if key == "subscriptions" {
            self.load_groups(act);
        }
    }

    fn pane(&self, view: &View<'_>) -> El {
        let look = view.look;
        let status_label = match self.connected {
            None => "Состояние неизвестно",
            Some(true) => "Подключено",
            Some(false) => "Отключено",
        };
        let status_colour = if self.connected == Some(true) {
            look.status_ok
        } else {
            look.fg.alpha(0.75)
        };
        let status_pill = el()
            .px(8.0)
            .py(2.0)
            .radius(999.0)
            .fill(look.elev.alpha(0.1))
            .child(
                text(status_label)
                    .font(look.font(11.0, 500.0))
                    .color(status_colour)
                    .single_line(),
            );
        // Padding lives on the row, not on the heading text, so the status pill aligns
        // vertically with "VPN" instead of centering against heading's asymmetric pt(18)/pb(8).
        let header = row()
            .pl(4.0)
            .pt(18.0)
            .pr(4.0)
            .pb(8.0)
            .items_center()
            .gap(8.0)
            .child(
                text("VPN")
                    .font(look.display_font(12.0, 600.0).tracking(0.48))
                    .color(look.fg.alpha(0.75))
                    .single_line(),
            )
            .child(status_pill);

        // Each subscription's state: what its provider said, how many servers it gave, and
        // the device id this machine sends it.
        let mut states = col().w_full().gap(6.0).py(10.0)
            .child(row().w_full().items_center().justify_between()
                .child(text("Состояние подписок").font(look.font(12.0, 400.0)).color(look.fg.alpha(0.78)).single_line())
                .child(controls::small_button(look, "hit:vpn-refresh".into(), if self.refreshing { "…" } else { "Обновить" }, ButtonKind::Normal, view.on(Self::refresh))));
        if self.groups.is_empty() {
            states = states.child(text("Подписок нет: добавьте ссылку выше.").font(look.font(12.0, 400.0)).color(look.fg.alpha(0.6)).wrap());
        }
        for (index, group) in self.groups.iter().enumerate() {
            let host = group["host"].as_str().unwrap_or_default();
            let title = group["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(host);
            let (state, alarm) = match (group["refusal"].as_str(), group["error"].as_str(), group["fetched"] == true) {
                (Some(refusal), _, _) => (refusal.to_string(), true),
                (None, Some(error), _) => (error.to_string(), true),
                (None, None, true) => (format!("серверов: {}", group["servers"].as_u64().unwrap_or(0)), false),
                (None, None, false) => ("ещё не загружена".to_string(), false),
            };
            states = states.child(
                col().key(format!("vpn-group-state:{index}")).w_full().gap(2.0).px(10.0).py(8.0).radius(9.0).fill(look.well.alpha(0.18))
                    .child(text(title.to_string()).font(look.font(13.0, 500.0)).color(look.fg).single_line().truncate())
                    .child(text(state).font(look.font(12.0, 400.0)).color(if alarm { look.status_error } else { look.fg.alpha(0.72) }).wrap())
                    .child(text(group["device_id"].as_str().map_or_else(
                            || "Идентификатор передаёт только резолвер".to_owned(),
                            |id| format!("Идентификатор устройства: {id}")))
                        .font(look.font(11.0, 400.0)).color(look.fg.alpha(0.6)).wrap_anywhere()),
            );
        }

        col().w_full().child(header).child(states)
    }
}
