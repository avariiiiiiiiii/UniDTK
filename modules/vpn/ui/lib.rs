//! VPN's native half (`r[modules.vertical-slice]`): the panel `modules/vpn/ui/vpn-panel.js`
//! and `vpn.css` draw — the state line with its switch, the server picker with its list and
//! "ПРОВЕРИТЬ ВСЕ", and "АВТО" — as a widget of the shell's contract. It draws in its opened
//! card and, compact, in a host's nesting zone (`.nested-body > .dash-vpn` drops the margin,
//! the padding and the background). The server list follows the subscription revision from
//! `vpn_status`, polled every 3 s while the panel is on screen. Writes (`vpn_connect`,
//! `vpn_disconnect`, the `auto_connect` setting) go through the interface door.

use std::cell::Cell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use rune::el::{col, el, row, text, El};
use rune::{Color, TextStyle};
use serde_json::{json, Value};
use unidtk_ui::widget::{Act, Init, LocalTime, Surface, SurfaceSize, Theme, View, Widget, WidgetType};

mod settings;

pub static WIDGET: WidgetType = WidgetType { id: "vpn", events: &[], make, settings: Some(settings::make), overlay_only: false };

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Vpn::default())
}

/// The page's poll interval while a panel is on screen.
const POLL: Duration = Duration::from_secs(3);

/// How long the panel waits for its `long` commands (`r[ipc.long-commands-off-thread]`).
/// A check gives every server 5 s at once; a connect has up to a 65 s cold-boot
/// bring-up + transport probe and may first wait for a check; a list may fetch the subscription (15 s).
const CHECK_WAIT: Duration = Duration::from_secs(60);
const CONNECT_WAIT: Duration = Duration::from_secs(75);
const LIST_WAIT: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Ping {
    ok: bool,
    ms: Option<u64>,
}

#[derive(Default)]
struct Vpn {
    subscription_revision: Option<u64>,
    servers_generation: u64,
    /// The server keys (`<subscription id>/<tag>`) for that revision, every subscription's.
    servers: Option<Vec<String>>,
    /// Each subscription's words and servers, in the order of the settings.
    groups: Vec<Group>,
    /// A server's name by its key, for showing.
    names: HashMap<String, String>,
    loading: bool,
    /// The last read failed: the picker offers "Ошибка подписки · повторить".
    failed: bool,
    /// The hidden `<select>`'s value: the server a connect asks for.
    selected: Option<String>,
    status: Option<Value>,
    busy: bool,
    /// The switch as the person set it while the command runs.
    pending: Option<bool>,
    pinging: bool,
    /// Bumped by every switch press and server pick: a check that ends after one does not
    /// connect to its fastest server behind the person's back.
    choice: u64,
    auto_pending: Option<bool>,
    pings: Option<HashMap<String, Ping>>,
    /// The server list is open.
    menu: bool,
    /// Drawn picker button rectangle (window/canvas points), for the popup's origin.
    picker_rect: Cell<[f32; 4]>,
    /// The server popup's target frame and corner radius, measured in the last panel draw.
    menu_geom: Cell<[f32; 4]>,
    menu_radius: Cell<f32>,
    visible: bool,
    polled: Option<Instant>,
    /// "ОБНОВИТЬ" runs: the subscription is fetched again.
    refreshing: bool,
}

/// One subscription in the list: its header, the provider's words (its refusal, its
/// announcement and the placeholder entries it sends in place of servers), a transport
/// failure, and its servers' keys.
#[derive(Clone, Debug, Default, PartialEq)]
struct Group {
    title: String,
    refusal: Option<String>,
    error: Option<String>,
    comments: Vec<String>,
    keys: Vec<String>,
}

impl Group {
    fn read(value: &Value) -> Self {
        let text = |field: &str| value[field].as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
        Group {
            title: text("title").or_else(|| text("host")).unwrap_or_default(),
            refusal: text("refusal"),
            error: text("error"),
            comments: value["comments"].as_array().into_iter().flatten()
                .filter_map(|c| c.as_str().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string))
                .collect(),
            keys: value["servers"].as_array().into_iter().flatten()
                .filter_map(|server| server["key"].as_str().map(str::to_string))
                .collect(),
        }
    }

    /// Its words, first the reason it gave no servers.
    fn notes(&self) -> impl Iterator<Item = (&str, bool)> {
        self.refusal.iter().chain(self.error.iter()).map(|t| (t.as_str(), true))
            .chain(self.comments.iter().map(|t| (t.as_str(), false)))
    }
}

/// `repairMojibake`: a UTF-8 tag read as Windows-1251 is turned back, when it decodes cleanly.
pub fn display_text(raw: &str) -> String {
    // WHATWG windows-1251 for 0x80..=0xFF (0x98 is U+0098).
    const HIGH: &str = "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—\u{98}™љ›њќћџ\u{a0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{ad}®Ї°±Ііґµ¶·ё№є»јЅѕїАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмнопрстуфхцчшщъыьэюя";
    let chars: Vec<char> = raw.chars().collect();
    let suspicious = chars.windows(2).any(|pair| matches!(pair[0], 'Р' | 'С') && ('\u{400}'..='\u{4ff}').contains(&pair[1]));
    if !suspicious {
        return raw.to_string();
    }
    let mut bytes = Vec::with_capacity(chars.len());
    for ch in chars {
        let byte = if (ch as u32) < 0x80 { Some(ch as u8) } else { HIGH.chars().position(|c| c == ch).map(|i| 0x80 + i as u8) };
        match byte {
            Some(byte) => bytes.push(byte),
            None => return raw.to_string(),
        }
    }
    match String::from_utf8(bytes) {
        Ok(repaired) if !repaired.contains('\u{fffd}') => repaired,
        _ => raw.to_string(),
    }
}

/// `formatSelectedVpnServer`.
fn server_line(status: &Value) -> String {
    // The refusal comes first: without it the switch just flips back and the
    // panel gives no reason (`#538`). A connect that failed has no selected tag
    // to name, so the bare reason is the whole line.
    if let Some(error) = status_error(status) {
        return match selected_name(status) {
            Some(tag) => format!("{} · {error}", display_text(tag)),
            None => error,
        };
    }
    let Some(tag) = selected_name(status) else { return "—".into() };
    let name = display_text(tag);
    let mut line = if let Some(ms) = status["proxyLatencyMs"].as_f64() {
        format!("{name} · прокси: {ms} мс")
    } else if status["proxyError"].as_str().is_some_and(|e| !e.is_empty()) || status["proxyError"] == true {
        format!("{name} · прокси: ошибка")
    } else if status["connecting"] == true {
        format!("{name} · прокси: …")
    } else {
        name
    };
    if status["connected"] == true && status["ipUnverified"] == true {
        line.push_str(" · IP: ?");
    }
    if let Some(skipped) = status["skippedServers"].as_u64().filter(|n| *n > 0) {
        line.push_str(&format!(" · пропущено в подписке: {skipped}"));
    }
    line
}

/// The reason the last connect or disconnect gave, when it gave one.
///
/// The kernel has carried this in `vpn_status.error` all along, and nothing drew
/// it: a refused connect (Happ's TUN holding the address, a dead server, a
/// subscription that would not resolve) flipped the switch back and said nothing,
/// so "the VPN does not work" was the only thing the panel showed (`#538`).
fn status_error(status: &Value) -> Option<String> {
    status["error"]
        .as_str()
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .map(str::to_string)
}

/// The selected server's name: `selected_name`, else its key.
fn selected_name(status: &Value) -> Option<&str> {
    ["selected_name", "selected_tag"].into_iter().find_map(|field| status[field].as_str().filter(|t| !t.is_empty()))
}

fn listed_tag<'a>(status: &'a Value, servers: &[String]) -> Option<&'a str> {
    status["selected_tag"].as_str()
        .filter(|tag| servers.iter().any(|server| server.as_str() == *tag))
}

impl Vpn {
    fn connected(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s["connected"] == true)
    }

    fn auto_on(&self) -> bool {
        self.auto_pending.unwrap_or_else(|| self.status.as_ref().is_some_and(|s| s["auto_connect"] == true || s["autoConnect"] == true))
    }

    fn load_servers(&mut self, act: &mut Act<'_>) {
        let Some(revision) = self.subscription_revision else { return };
        if self.loading || !self.visible {
            return;
        }
        self.loading = true;
        self.failed = false;
        act.call_within("vpn_list_servers", json!({ "subscriptionRevision": revision }), LIST_WAIT, move |vpn: &mut Vpn, result, _act| {
            // The fetch logs its own failure (`fetch_servers`); the refusal is drawn in the
            // picker, so a second copy in the journal would say it twice.
            let _ = vpn.receive_servers(revision, result);
        });
    }

    /// "ОБНОВИТЬ": the subscription fetched again, for a provider that gave no servers
    /// (a device freed at the provider lets this one in on the next answer).
    fn refetch(&mut self, revision: u64, act: &mut Act<'_>) {
        if self.refreshing || self.subscription_revision != Some(revision) {
            return;
        }
        self.refreshing = true;
        act.call_within("vpn_refresh_servers", json!({}), LIST_WAIT, move |vpn: &mut Vpn, result, act| {
            vpn.refreshing = false;
            if let Err(error) = result {
                act.error(format!("VPN: {error}"));
            }
            if vpn.subscription_revision == Some(revision) {
                vpn.servers = None;
                vpn.load_servers(act);
            }
        });
    }

    fn receive_servers(&mut self, revision: u64, result: Result<Value, String>) -> Option<String> {
        if self.subscription_revision != Some(revision) {
            return None;
        }
        self.loading = false;
        match result {
            Ok(list) => {
                if let Some(generation) = list["servers_generation"].as_u64() {
                    if generation < self.servers_generation {
                        return None; // A late cache reply must not replace the fresh list.
                    }
                    self.servers_generation = generation;
                }
                let groups: Vec<Value> = list["groups"].as_array().cloned().unwrap_or_default();
                self.names = groups.iter()
                    .flat_map(|group| group["servers"].as_array().cloned().unwrap_or_default())
                    .filter_map(|server| Some((server["key"].as_str()?.to_string(), server["tag"].as_str()?.to_string())))
                    .collect();
                self.groups = groups.iter().map(Group::read).collect();
                let tags: Vec<String> = self.groups.iter().flat_map(|group| group.keys.clone()).collect();
                if self.selected.as_ref().map_or(true, |tag| !tags.contains(tag)) {
                    self.selected = self.status.as_ref().and_then(|status| listed_tag(status, &tags))
                        .map(str::to_string).or_else(|| tags.first().cloned());
                }
                self.servers = Some(tags);
                None
            }
            Err(error) => {
                self.failed = true;
                Some(error)
            }
        }
    }

    /// `refreshVpnStatus` also checks whether the visible picker needs a new list.
    fn refresh(&mut self, act: &mut Act<'_>) {
        self.polled = Some(Instant::now());
        act.call("vpn_status", json!({}), |vpn: &mut Vpn, result, act| {
            if vpn.receive_status(result) {
                vpn.load_servers(act);
            }
            if !vpn.menu {
                act.close_popup("vpn-menu");
            }
        });
    }

    fn receive_status(&mut self, result: Result<Value, String>) -> bool {
        let Ok(status) = result else {
            self.failed |= self.subscription_revision.is_none();
            return false;
        };
        let revision = status["subscription_revision"].as_u64();
        if let Some(revision) = revision {
            match self.subscription_revision {
                Some(previous) if previous > revision => return false,
                Some(previous) if previous == revision => {
                    // A settings-pane or background refresh may change the picker
                    // without changing the saved URL or its subscription revision.
                    if let Some(generation) = status["servers_generation"].as_u64() {
                        if generation < self.servers_generation {
                            return false;
                        }
                        if generation > self.servers_generation {
                            self.servers_generation = generation;
                            self.servers = None;
                            self.names.clear();
                            self.groups.clear();
                            self.pings = None;
                            self.failed = false;
                            self.menu = false;
                        }
                    }
                }
                _ => {
                    self.subscription_revision = Some(revision);
                    self.servers_generation = status["servers_generation"].as_u64().unwrap_or(0);
                    self.servers = None;
                    self.groups.clear();
                    self.names.clear();
                    self.selected = None;
                    self.pings = None;
                    self.loading = false;
                    self.failed = false;
                    self.pinging = false;
                    self.menu = false;
                }
            }
            if !self.busy {
                if let Some(tag) = self.servers.as_deref().and_then(|tags| listed_tag(&status, tags)) {
                    self.selected = Some(tag.to_string());
                }
            }
        } else {
            self.failed |= self.subscription_revision.is_none();
        }
        self.status = Some(status);
        revision.is_some() && self.visible && self.servers.is_none() && !self.loading && !self.failed
    }

    /// `runVpnToggle`.
    fn toggle(&mut self, next: bool, act: &mut Act<'_>) {
        // The press came from the switch, so the picker it sits over is folded away.
        if self.menu {
            self.menu = false;
            act.close_popup("vpn-menu");
        }
        self.menu = false;
        if self.busy {
            self.refresh(act);
            return;
        }
        if next && self.subscription_revision.is_none() {
            return;
        }
        self.choice += 1;
        self.busy = true;
        self.pending = Some(next);
        let (cmd, args) = if next {
            let tag = self.servers.as_ref().and_then(|_| self.selected.clone());
            ("vpn_connect", json!({ "key": tag, "subscriptionRevision": self.subscription_revision }))
        } else {
            ("vpn_disconnect", json!({}))
        };
        act.call_within(cmd, args, CONNECT_WAIT, |vpn: &mut Vpn, result, act| {
            if let Err(error) = result {
                act.error(format!("VPN: {error}"));
            }
            vpn.busy = false;
            vpn.pending = None;
            vpn.refresh(act);
        });
    }

    /// `connectTo`: a server from the list, or the fastest after a check.
    fn connect_to(&mut self, tag: String, revision: u64, act: &mut Act<'_>) {
        if self.subscription_revision != Some(revision) {
            return;
        }
        if self.servers.as_ref().is_some_and(Vec::is_empty) {
            act.error("Рабочих серверов не найдено");
            return;
        }
        if self.busy || self.connecting() {
            // The pick used to vanish without a word while a connect ran.
            act.toast("VPN: подключение уже идёт");
            return;
        }
        self.choice += 1;
        self.busy = true;
        self.selected = Some(tag.clone());
        act.call_within("vpn_connect", json!({ "key": tag, "subscriptionRevision": revision }), CONNECT_WAIT, |vpn: &mut Vpn, result, act| {
            if let Err(error) = result {
                act.error(format!("VPN: {error}"));
            }
            vpn.busy = false;
            vpn.refresh(act);
        });
    }

    /// `pingAllServers`: every server checked, the list sorted by the answer, the fastest taken.
    fn ping_all(&mut self, revision: u64, act: &mut Act<'_>) {
        if self.pinging || !self.menu_is_current(revision) {
            return;
        }
        self.pinging = true;
        let choice = self.choice;
        act.call_within("vpn_ping_all", json!({ "subscriptionRevision": revision }), CHECK_WAIT, move |vpn: &mut Vpn, result, act| {
            if !vpn.finish_ping(revision) {
                return;
            }
            match result {
                Ok(list) => {
                    let rows: Vec<(String, Ping)> = list.as_array().into_iter().flatten().filter_map(|r| {
                        let tag = r["key"].as_str()?.to_string();
                        Some((tag, Ping { ok: r["ok"] == true, ms: r["latencyMs"].as_f64().filter(|m| m.is_finite()).map(|m| m.round() as u64) }))
                    }).collect();
                    let best = rows.iter().filter(|(_, p)| p.ok && p.ms.is_some()).min_by_key(|(_, p)| p.ms).map(|(tag, p)| (tag.clone(), p.ms.unwrap_or(0)));
                    vpn.pings = Some(rows.into_iter().collect());
                    match best {
                        // The page's `pingAllServers` takes the fastest, unless the person
                        // switched or picked a server while the check ran.
                        Some((tag, ms)) if vpn.choice == choice => {
                            act.toast(format!("⚡ {} · {ms} мс", vpn.name(&tag)));
                            vpn.connect_to(tag, revision, act);
                        }
                        Some((tag, ms)) => act.toast(format!("⚡ {} · {ms} мс", vpn.name(&tag))),
                        None => act.error("Рабочих серверов не найдено"),
                    }
                }
                Err(error) => act.error(format!("Проверка: {error}")),
            }
        });
    }

    fn finish_ping(&mut self, revision: u64) -> bool {
        if self.subscription_revision != Some(revision) {
            return false;
        }
        self.pinging = false;
        true
    }

    fn menu_is_current(&self, revision: u64) -> bool {
        self.menu && self.visible && self.subscription_revision == Some(revision)
    }

    fn set_auto(&mut self, next: bool, act: &mut Act<'_>) {
        self.auto_pending = Some(next);
        // The switch is the VPN's declared setting (`r[modules.settings-contract]`); the
        // last press wins, so no version is sent.
        act.call("settings_set", json!({ "module": "vpn", "key": "auto_connect", "value": next }), |vpn: &mut Vpn, result, act| {
            if let Err(error) = result {
                act.error(format!("VPN: {error}"));
            }
            vpn.auto_pending = None;
            vpn.refresh(act);
        });
    }

    /// The picker's text and whether it can be pressed: the chosen server, "Загрузка…",
    /// the subscription error with a retry, or, when the provider sent no servers, its own
    /// words (a device limit, "your app is not supported").
    /// The kernel dialled without a press here (the auto-connect at startup), so the switch
    /// is already travelling and a second one would race it.
    fn connecting(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s["connecting"] == true)
    }

    /// Whether the picker may open: not while a call runs, and not while the backend itself
    /// is dialling.
    fn picker_can_open(&self) -> bool {
        !self.busy && !self.connecting()
    }

    fn picker_label(&self) -> (String, bool) {
        if self.loading || self.refreshing {
            return ("Загрузка…".to_string(), false);
        }
        if self.failed {
            return ("Ошибка подписки · повторить".to_string(), true);
        }
        let Some(servers) = &self.servers else { return ("Загрузка…".to_string(), false) };
        if servers.is_empty() {
            if let Some((said, _)) = self.groups.iter().flat_map(Group::notes).next() {
                return (display_text(said), self.picker_can_open());
            }
        }
        let shown = self.selected.as_ref().filter(|s| servers.contains(s)).or(servers.first());
        (shown.map_or_else(|| "Выберите сервер".to_string(), |key| self.name(key)), self.picker_can_open())
    }

    /// A server's name by its key, as the panel shows it.
    fn name(&self, key: &str) -> String {
        display_text(self.names.get(key).map_or(key, String::as_str))
    }

    /// The servers in the list's order: by the last check (answered fastest first, then
    /// failed, then unchecked), else as the subscription lists them.
    fn ordered(&self, keys: &[String]) -> Vec<String> {
        let mut servers = keys.to_vec();
        if let Some(pings) = &self.pings {
            let rank = |tag: &String| match pings.get(tag) {
                Some(Ping { ok: true, ms: Some(ms) }) => (0, *ms),
                Some(_) => (1, 0),
                None => (2, 0),
            };
            servers.sort_by_key(rank);
        }
        servers
    }

    /// The panel height, `width` wide; `nested` is the compact form inside a host.
    fn panel_height(&self, theme: &Theme, width: f32, nested: bool) -> f32 {
        let error = self.status.as_ref().and_then(status_error);
        let error_style = body(theme, 11.0);
        let error_width = width - if nested { 0.0 } else { 28.0 };
        let error_height = error.as_deref().map_or(0.0, |message| {
            let (_, measured) = rune::text::measure(message, &[], error_style, Some(error_width.max(1.0)));
            measured.min(2.0 * 14.0)
        });
        let mut height = 2.0 + 28.0 + 8.0 + 30.0 + 8.0 + 28.0;
        if error.is_some() {
            height += 8.0 + error_height;
        }
        if !nested {
            height += 20.0 + 14.0;
        }
        height
    }

    /// The height of the scrollable server list, matching `server_menu_parts`.
    fn server_menu_list_height(&self, v: &View<'_>, width: f32) -> f32 {
        let theme = v.theme;
        let note_style = body(theme, 10.4);
        let note_width = (width - 12.0 - 18.0).max(1.0);
        let headers = self.groups.len() > 1;
        let mut list_h: f32 = -2.0;
        for group in &self.groups {
            if headers {
                list_h += 24.0 + 2.0;
            }
            for (note, _) in group.notes() {
                let note = display_text(note);
                let (_, measured) = rune::text::measure(&note, &[], note_style, Some(note_width));
                list_h += measured.min(4.0 * 12.6) + 8.0 + 2.0;
            }
            for _ in self.ordered(&group.keys) {
                list_h += 30.0 + 2.0;
            }
        }
        list_h.clamp(0.0, 200.0)
    }

    /// Computes and caches the floating server-picker frame in canvas coordinates.
    /// Called from both `panel` (standalone card) and `overlay_popup` (which receives
    /// the open card or nesting host's canvas frame, e.g. Clock).
    fn update_menu_geom(&self, v: &View<'_>) {
        let menu_w = (v.frame.w - 32.0).clamp(240.0, 360.0);
        let list_h = self.server_menu_list_height(v, menu_w);
        let menu_h = 6.0 + 32.5 + list_h + 6.0 + 2.0;
        let max_x = (v.canvas.0 - menu_w - 8.0).max(8.0);
        let max_y = (v.canvas.1 - menu_h - 8.0).max(8.0);
        let r = self.picker_rect.get();
        let (x, y) = if r[2] > 1.0 && r[3] > 1.0 {
            let x = (r[0] + (r[2] - menu_w) * 0.5).clamp(8.0, max_x);
            let above = r[1] - menu_h - 6.0;
            let below = r[1] + r[3] + 6.0;
            let y = if above >= 8.0 {
                above
            } else if below + menu_h <= v.canvas.1 - 8.0 {
                below
            } else {
                above.clamp(8.0, max_y)
            };
            (x, y)
        } else {
            let x = (v.frame.x + (v.frame.w - menu_w) / 2.0).clamp(8.0, max_x);
            let y = (v.frame.y + v.frame.h - menu_h - 46.0).clamp(8.0, max_y);
            (x, y)
        };
        self.menu_geom.set([x, y, menu_w, menu_h]);
        self.menu_radius.set(v.theme.radius_card.min(20.0));
    }

    /// The panel and its height, `width` wide; `nested` is the compact form inside a host.
    fn panel(&self, v: &View<'_>, width: f32, nested: bool) -> (El, f32) {
        if !nested {
            self.update_menu_geom(v);
        }
        let height = self.panel_height(v.theme, width, nested);
        let key = format!("{}:{}", if nested { "nested" } else { "card" }, v.id);
        let on = self.pending.unwrap_or_else(|| self.connected());
        let connected = self.connected();
        let connecting = self.connecting();
        let status = self.status.as_ref();
        let line = status.map(server_line).unwrap_or_else(|| "—".into());
        let error = status.and_then(status_error);
        let (picker_label, picker_enabled) = self.picker_label();
        let auto_on = self.auto_on();
        let auto_pending = self.auto_pending.is_some();
        let version = (
            (v.theme_rev, v.ink, width.to_bits(), nested, self.subscription_revision),
            (on, connected, connecting, picker_enabled, self.busy, self.loading, self.refreshing, auto_on, auto_pending),
            (line.clone(), picker_label.clone(), error.clone()),
        );
        let dash = rune::memo(format!("vpn-panel:{key}"), version, move || {
            let theme = v.theme;
            let ink = v.ink;
            let label = if connecting {
                "VPN: подключение…"
            } else if connected {
                "VPN: включён"
            } else {
                "VPN: выключен"
            };
            let shield = v.svg(r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2 4 6v6c0 5 3.4 8.7 8 10 4.6-1.3 8-5 8-10V6l-8-4Z" /></svg>"#, 16.0, if connected { theme.status_ok } else { ink.alpha(0.4) });
            let icon = col().size(28.0, 28.0).radius(14.0).items_center().justify_center()
                .fill(if connected { theme.status_ok.alpha(0.1) } else { theme.bg_elevated.alpha(0.06) })
                .child(shield);
            let busy = self.busy;
            let top = row().w_full().h(28.0).gap(10.0).items_center()
                .child(icon)
                .child(
                    col().grow(1.0).min_w(0.0)
                        .child(text(label.to_uppercase()).font(accent(theme, 11.0)).color(ink.alpha(0.88)).single_line())
                        .child(text(line).font(body(theme, 11.0)).color(ink.alpha(0.62)).single_line().truncate()),
                )
                // Off stays pressable: with an empty or expired server list the tunnel is still
                // the thing to switch off (`vpn_connect` accepts no key and takes the selected
                // one, so "no servers" must not lock the switch).
                .child(switch(v, format!("hit:vpn-toggle:{key}"), on, busy || self.loading || self.refreshing || (!on && self.subscription_revision.is_none()), |vpn: &mut Vpn, act| {
                    let next = !vpn.pending.unwrap_or_else(|| vpn.connected());
                    vpn.toggle(next, act);
                }));

            let mut button = row().key(format!("hit:vpn-server:{key}")).w_full().min_h(30.0).pl(8.0).pr(10.0).py(5.0).gap(6.0).radius(8.0).items_center().justify_between()
                .fill(theme.bg_elevated.alpha(0.06)).border(1.0, theme.bg_elevated.alpha(0.14)).border_layout()
                .hover(theme.bg_elevated.alpha(0.1))
                .focusable(picker_enabled).focus_ring(2.0, 2.0, theme.accent)
                .opacity(if picker_enabled { 1.0 } else { 0.55 })
                .child(text(picker_label).font(body(theme, 11.2)).color(ink).single_line().truncate().grow(1.0).min_w(0.0))
                .child(text("⌄").font(body(theme, 12.8)).color(ink.alpha(0.82)).single_line());
            let revision = self.subscription_revision;
            if picker_enabled {
                button = button.on_drawn_layout_tx(v.on_drawn_layout::<Vpn>(|vpn, rect, act| {
                    vpn.picker_rect.set(rect);
                    act.tx.live_only();
                }));
                button = button.on_press(v.on(move |vpn: &mut Vpn, act| {
                    if vpn.busy || vpn.connecting() || !vpn.visible || vpn.subscription_revision != revision {
                        return;
                    }
                    // No servers but the provider's words: the list opens on them.
                    let only_notes = vpn.servers.as_ref().is_some_and(Vec::is_empty) && vpn.groups.iter().any(|g| g.notes().next().is_some());
                    if !only_notes && (vpn.failed || vpn.servers.as_ref().map_or(true, Vec::is_empty)) {
                        if revision.is_some() {
                            vpn.load_servers(act);
                        } else {
                            vpn.failed = false;
                            vpn.refresh(act);
                        }
                        return;
                    }
                    if vpn.menu {
                        vpn.menu = false;
                        act.close_popup("vpn-menu");
                    } else {
                        let g = vpn.menu_geom.get();
                        if g[2] > 1.0 && g[3] > 1.0 {
                            let target = unidtk_ui::widget::Placement { x: g[0], y: g[1], w: g[2], h: g[3] };
                            let r = vpn.picker_rect.get();
                            let origin = if r[2] > 1.0 && r[3] > 1.0 {
                                unidtk_ui::widget::Placement { x: r[0], y: r[1], w: r[2], h: r[3] }
                            } else {
                                unidtk_ui::widget::Placement { x: target.x + target.w * 0.5, y: target.y + target.h, w: 1.0, h: 1.0 }
                            };
                            let origin = unidtk_ui::surface::project_origin(origin, target);
                            vpn.menu = true;
                            act.open_popup("vpn-menu", target, origin, 9.0, vpn.menu_radius.get());
                        }
                    }
                    act.redraw();
                }));
            }
            let picker = el().w_full().child(button);

            let notice = error.as_ref().map(|message| {
                let error_style = body(theme, 11.0);
                el().w_full().child(
                    text(message)
                        .font(error_style)
                        .color(theme.status_error)
                        .max_lines(2)
                        .wrap_anywhere(),
                )
            });

            let auto = row().w_full().pt(2.0).h(28.0).items_center().justify_between()
                .child(text("АВТО").font(accent(theme, 11.0).tracking(0.48)).color(ink.alpha(0.68)))
                .child(switch(v, format!("hit:vpn-auto:{key}"), auto_on, auto_pending, |vpn: &mut Vpn, act| {
                    let next = !vpn.auto_on();
                    vpn.set_auto(next, act);
                }));

            // `vpnPanel.addEventListener("click", e => e.stopPropagation())`: a press on the panel
            // does not fold the card it is in.
            let mut dash = v.swallow(col().key(format!("vpn-panel:{key}")).w(width).gap(8.0).radius(14.0).border(1.0, theme.bg_elevated.alpha(0.05)).border_layout()
                .child(top).child(picker));
            if let Some(notice) = notice {
                dash = dash.child(notice);
            }
            dash = dash.child(auto);
            if !nested {
                dash = dash.px(14.0).py(10.0).fill(theme.bg_elevated.alpha(0.03)).mt(14.0);
            }
            dash
        });
        (dash, height)
    }

    /// `.vpn-server-menu`: above the picker, the list at most 200 px, options fading up one
    /// after another as the page's `vpnOptIn` (22 ms apart).
    fn server_menu_parts(&self, v: &View<'_>, width: f32, revision: u64) -> (El, El, f32) {
        let theme = v.theme;
        let ink = v.ink;
        // With no servers there is nothing to check: the button fetches the subscription
        // again instead, for a provider that answers once a device is freed.
        let no_servers = self.servers.as_ref().map_or(true, Vec::is_empty);
        let busy = if no_servers { self.refreshing } else { self.pinging };
        let label = match (no_servers, busy) {
            (true, true) => "ОБНОВЛЕНИЕ…",
            (true, false) => "ОБНОВИТЬ",
            (false, true) => "ПРОВЕРКА…",
            (false, false) => "ПРОВЕРИТЬ ВСЕ",
        };
        let head = row().w_full().px(4.0).pt(2.0).pb(6.0).mb(4.0).items_center().justify_between()
            .border_sides([0.0, 0.0, 1.0, 0.0], theme.bg_elevated.alpha(0.07))
            .child(text("СЕРВЕРЫ").font(accent(theme, 9.6).tracking(1.34)).color(ink.alpha(0.5)))
            .child({
                let mut button = el().key(if no_servers { "hit:vpn-refetch" } else { "hit:vpn-ping" }).px(9.0).py(3.0).radius(999.0)
                    .fill(theme.bg_elevated.alpha(0.06)).border(1.0, theme.bg_elevated.alpha(if busy { 0.12 } else { 0.18 })).border_layout()
                    .hover(theme.bg_elevated.alpha(0.14))
                    .child(text(label).font(accent(theme, 9.6).tracking(0.96)).color(if busy { ink.alpha(0.6) } else { ink }));
                if !busy {
                    button = button.on_press(v.on(move |vpn: &mut Vpn, act| {
                        if no_servers { vpn.refetch(revision, act) } else { vpn.ping_all(revision, act) }
                    }));
                }
                button
            });
        // Each subscription in turn: a header when there are several, the provider's words
        // (its refusal or a transport failure, its announcement and placeholders) as rows
        // nobody can pick, then its servers by the last check. The page (frozen until G5) has
        // no such rows.
        let note_style = body(theme, 10.4);
        let note_width = (width - 12.0 - 18.0).max(1.0);
        let headers = self.groups.len() > 1;
        let mut list = col().w_full().gap(2.0);
        let mut list_h: f32 = -2.0;
        let mut row_index = 0usize;
        for (group_index, group) in self.groups.iter().enumerate() {
            if headers {
                list = list.child(
                    el().key(format!("vpn-group:{group_index}")).w_full().px(9.0).pt(6.0).pb(2.0)
                        .child(text(display_text(&group.title).to_uppercase()).font(accent(theme, 9.6).tracking(0.96)).color(ink.alpha(0.5)).single_line().truncate()),
                );
                list_h += 24.0 + 2.0;
            }
            for (note_index, (note, alarm)) in group.notes().enumerate() {
                let note = display_text(note);
                let (_, measured) = rune::text::measure(&note, &[], note_style, Some(note_width));
                list_h += measured.min(4.0 * 12.6) + 8.0 + 2.0;
                // The width the text breaks at: inside the scroll it would otherwise lay out
                // on one line and be cut at the menu's edge (seen live, session 152).
                list = list.child(
                    el().key(format!("vpn-note:{group_index}:{note_index}")).w_full().px(9.0).py(4.0)
                        .child(text(note).font(note_style).color(if alarm { theme.status_error } else { ink.alpha(0.55) }).max_lines(4).wrap_anywhere().w(note_width)),
                );
            }
            for key in self.ordered(&group.keys) {
                let selected = self.selected.as_deref() == Some(key.as_str());
                // The page's tiers: answered under 300 ms, under 700, slower.
                let badge = match self.pings.as_ref().and_then(|p| p.get(&key)) {
                    Some(Ping { ok: true, ms: Some(ms) }) => {
                        let colour = if *ms < 300 { theme.status_ok } else if *ms < 700 { theme.status_warn } else { theme.status_error };
                        row().items_end()
                            .child(text(ms.to_string()).font(accent(theme, 9.6)).color(colour))
                            .child(text("мс").font(accent(theme, 8.0)).color(colour.alpha(0.55)).ml(1.0))
                    }
                    Some(_) => row().child(text("ошибка").font(accent(theme, 9.6)).color(theme.status_error)),
                    None => row().w(14.0).justify_end().child(el().size(4.0, 4.0).radius(2.0).fill(theme.bg_elevated.alpha(0.2))),
                };
                let choose = key.clone();
                list = list.child(
                    row().key(format!("hit:vpn-option:{key}")).w_full().min_h(30.0).px(9.0).py(6.0).gap(8.0).radius(8.0).items_center().justify_between()
                        .fill(if selected { theme.status_ok.alpha(0.14) } else { Color::TRANSPARENT })
                        .hover(theme.bg_elevated.alpha(0.08))
                        .child(text(self.name(&key)).font(body(theme, 10.4)).color(ink).single_line().truncate().grow(1.0).min_w(0.0))
                        .child(badge)
                        .transition(rune::Transition::offset(0.0, 6.0).combined(rune::Transition::opacity()))
                        .enter_delay(if v.motion.reduced { 0.0 } else { row_index as f32 * 0.022 })
                        .on_press(v.on(move |vpn: &mut Vpn, act| {
                            if vpn.menu_is_current(revision) {
                                vpn.menu = false;
                                act.close_popup("vpn-menu");
                                vpn.connect_to(choose.clone(), revision, act);
                            }
                        })),
                );
                list_h += 30.0 + 2.0;
                row_index += 1;
            }
        }
        let list_h = list_h.clamp(0.0, 200.0);
        (head, list, list_h)
    }

    /// `.vpn-server-menu`, drawn as an unclipped floating popup above the open host/card
    /// through the canonical popup morph (origin is the drawn picker button).
    fn server_menu(&self, v: &View<'_>, revision: u64, frame: unidtk_ui::widget::Placement, pose: unidtk_ui::widget::MorphPose) -> El {
        let theme = v.theme;
        let (head, list, _) = self.server_menu_parts(v, frame.w, revision);
        let list_h = (frame.h - (6.0 + 32.5 + 6.0 + 2.0)).max(0.0);
        let radius = self.menu_radius.get().min(20.0);
        let mut body = col().key("vpn-menu-content").w(frame.w).h(frame.h).padding(6.0).radius(radius);
        if theme.uses_glass_shader() {
            // The outer `clip_el_surface` renders the live refracting Liquid Glass popup, so
            // the content paints no fill of its own — only the hairline border stays
            // (`r[theme.tokens-only]`, `r[shell.one-morph]`).
            body = body.border(1.0, theme.bg_elevated.alpha(theme.border_opacity.max(0.14))).border_layout();
        } else {
            body = body.fill(v.panel_surface_color_alpha()).border(1.0, theme.bg_elevated.alpha(0.1)).border_layout();
        }
        let content = v.swallow(
            body
                .child(head)
                .child(col().key("vpn-menu-scroll").w_full().h(list_h).min_h(0.0).scroll(rune::ScrollSpec { stick_bottom: false }).child(list)),
        );
        unidtk_ui::surface::clip_el_surface(
            "hit:vpn-menu",
            frame,
            pose,
            theme,
            &unidtk_ui::widget::SurfaceSpec::popup(theme.panel_surface_color(), radius),
            content,
        )
    }
}

fn accent(theme: &Theme, size: f32) -> TextStyle {
    TextStyle::new(size, 400.0).family(Theme::family(theme.font_display)).lh_normal()
}

fn body(theme: &Theme, size: f32) -> TextStyle {
    TextStyle::new(size, 400.0).family(Theme::family(theme.font_body)).lh_normal()
}

/// `.vpn-toggle`: 44 x 28 hit target around a 38 x 22 pill track, 16 px white knob, focus ring
/// and high-contrast off track (#522, #523, #481).
fn switch(v: &View<'_>, key: String, on: bool, disabled: bool, press: impl Fn(&mut Vpn, &mut Act<'_>) + 'static) -> El {
    let theme = v.theme;
    // `transition: transform var(--dur-hover) ease`.
    let ease = v.motion.tween(v.motion.duration(unidtk_ui::widget::Token::Hover), unidtk_ui::motion::EASE);
    let track = el().size(38.0, 22.0).radius(11.0)
        .fill(if on { theme.status_ok } else { v.ink.alpha(0.36) })
        .child(el().absolute(3.0, 3.0).size(16.0, 16.0).radius(8.0).fill(Color::WHITE).offset(if on { 16.0 } else { 0.0 }, 0.0).offset_motion(ease));
    let mut toggle = col().key(key).size(44.0, 28.0).radius(14.0).items_center().justify_center()
        .focusable(!disabled).focus_ring(2.0, 2.0, theme.accent)
        .opacity(if disabled { 0.6 } else { 1.0 })
        .child(track);
    if !disabled {
        toggle = toggle.on_press(v.on(press));
    }
    toggle
}

impl Widget for Vpn {
    fn content(&self, v: &View<'_>) -> Option<El> {
        Some(self.panel(v, v.frame.w - 2.0 - 32.0, false).0)
    }

    fn surface(&self, v: &View<'_>) -> Option<Surface> {
        // The panel is a header card's body: its content plus the header's chrome (the same
        // 80 the shell used to add for every `Body`).
        Some(Surface { size: SurfaceSize::Body(self.panel_height(v.theme, v.frame.w - 2.0 - 32.0, false) + 80.0), nest: None })
    }

    fn compact(&self, v: &View<'_>) -> Option<(El, f32)> {
        Some(self.panel(v, v.frame.w, true))
    }

    /// The open (or folding) server picker, drawn by the shell as an unclipped floating popup
    /// above the open card or nesting host (`r[shell.widget-contract]`).
    fn overlay_popup(&self, v: &View<'_>) -> Option<El> {
        if v.frame.w > 1.0 && v.frame.h > 1.0 {
            self.update_menu_geom(v);
        }
        let revision = self.subscription_revision?;
        let (frame, pose) = v.morph("vpn-menu")?;
        if !self.menu && !v.morph_alive("vpn-menu") { return None; }
        Some(self.server_menu(v, revision, frame, pose))
    }

    fn wake(&self, _now: &LocalTime) -> Option<f64> {
        if !self.visible {
            return None;
        }
        let due = self.polled.map_or(Duration::ZERO, |at| (at + POLL).saturating_duration_since(Instant::now()));
        Some(due.as_secs_f64())
    }

    fn tick(&mut self, _now: &LocalTime, act: &mut Act<'_>) -> bool {
        if self.visible && self.polled.map_or(true, |at| at.elapsed() >= POLL) {
            self.refresh(act);
        }
        false
    }

    /// Check for subscription changes on open. Off screen, close the menu and stop polling.
    fn shown(&mut self, visible: bool, act: &mut Act<'_>) {
        self.visible = visible;
        if visible {
            if self.servers.is_none() {
                self.failed = false;
            }
            self.refresh(act);
        } else {
            if self.menu {
                self.menu = false;
                act.close_popup("vpn-menu");
            }
        }
    }

    fn escape(&mut self, act: &mut Act<'_>) -> bool {
        if self.menu {
            self.menu = false;
            act.close_popup("vpn-menu");
            act.redraw();
            return true;
        }
        false
    }

    fn outside(&mut self, act: &mut Act<'_>) -> bool {
        if self.menu {
            self.menu = false;
            act.close_popup("vpn-menu");
            act.redraw();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_read_as_windows_1251_is_turned_back() {
        // "Германия" in UTF-8, decoded as Windows-1251.
        let broken: String = "Германия".bytes().map(|b| if b < 0x80 { b as char } else {
            "ЂЃ‚ѓ„…†‡€‰Љ‹ЊЌЋЏђ‘’“”•–—\u{98}™љ›њќћџ\u{a0}ЎўЈ¤Ґ¦§Ё©Є«¬\u{ad}®Ї°±Ііґµ¶·ё№є»јЅѕїАБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмнопрстуфхцчшщъыьэюя".chars().nth((b - 0x80) as usize).unwrap()
        }).collect();
        assert_ne!(broken, "Германия");
        assert_eq!(display_text(&broken), "Германия");
        assert_eq!(display_text("Россия 🇷🇺"), "Россия 🇷🇺", "clean Cyrillic stays");
        assert_eq!(display_text("nl-ams-01"), "nl-ams-01");
    }

    #[test]
    fn the_server_line_names_the_proxy_and_the_skipped() {
        assert_eq!(server_line(&json!({})), "—");
        assert_eq!(server_line(&json!({ "selected_tag": "de", "proxyLatencyMs": 120 })), "de · прокси: 120 мс");
        assert_eq!(server_line(&json!({ "selected_tag": "de", "connecting": true })), "de · прокси: …");
        assert_eq!(server_line(&json!({ "selected_tag": "de", "connected": true, "ipUnverified": true, "skippedServers": 2 })), "de · IP: ? · пропущено в подписке: 2");
    }

    #[test]
    fn a_refused_connect_says_why_on_the_line() {
        // #538: the reason `vpn_status.error` carries used to reach no panel.
        let reason = "Happ VPN/TUN is active; disconnect Happ before starting wallpaper VPN";
        assert_eq!(server_line(&json!({ "error": reason })), reason);
        assert_eq!(server_line(&json!({ "selected_tag": "de", "error": reason })), format!("de · {reason}"));
        assert_eq!(status_error(&json!({ "error": "   " })), None);
        assert_eq!(status_error(&json!({ "error": null })), None);
        assert_eq!(status_error(&json!({})), None);
        // A live tunnel reports no error, so nothing is drawn.
        assert_eq!(status_error(&json!({ "connected": true, "error": null })), None);
    }

    #[test]
    fn the_panel_polls_only_while_on_screen() {
        let mut vpn = Vpn::default();
        assert_eq!(vpn.wake(&LocalTime::default()), None);
        vpn.visible = true;
        assert_eq!(vpn.wake(&LocalTime::default()), Some(0.0), "never read: now");
        vpn.polled = Some(Instant::now());
        assert!(vpn.wake(&LocalTime::default()).unwrap() > 2.9);
    }

    // Live, 2026-11-26: the provider sent placeholders only ("Лимит устройств достигнут"),
    // and the picker would have said "Выберите сервер" over an empty list.
    /// One subscription holding servers of these keys (the name is the key).
    fn list(keys: &[&str]) -> Value {
        let servers: Vec<Value> = keys.iter().map(|key| json!({ "key": key, "tag": key })).collect();
        json!({ "groups": [{ "id": "a", "host": "a.example", "title": null, "refusal": null, "comments": [], "error": null, "servers": servers }] })
    }

    #[test]
    fn with_no_servers_the_picker_says_what_the_provider_said() {
        let mut vpn = Vpn { visible: true, ..Vpn::default() };
        assert!(vpn.receive_status(Ok(json!({ "subscription_revision": 4 }))));
        vpn.receive_servers(4, Ok(list(&[])));
        assert_eq!(vpn.picker_label(), ("Выберите сервер".to_string(), true));
        vpn.receive_servers(4, Ok(json!({ "groups": [{
            "id": "a", "host": "zestful.example", "title": null, "error": null, "servers": [],
            "comments": ["📱 Лимит устройств достигнут", " ", "🤖 Telegram: @bot"],
            "refusal": "Лимит устройств подписки исчерпан: удалите старое устройство у провайдера",
        }] })));
        assert_eq!(vpn.groups[0].comments.len(), 2, "a blank comment is dropped");
        assert_eq!(vpn.groups[0].title, "zestful.example", "no title: the host heads the group");
        assert_eq!(vpn.picker_label().0, "Лимит устройств подписки исчерпан: удалите старое устройство у провайдера");
        // Two subscriptions: one refuses, the other's servers are listed by name.
        vpn.receive_servers(4, Ok(json!({ "groups": [
            { "id": "a", "host": "a.example", "title": "A", "refusal": "нет", "comments": [], "error": null, "servers": [] },
            { "id": "b", "host": "b.example", "title": "B", "refusal": null, "comments": [], "error": null,
              "servers": [{ "key": "b/🇪🇪 Estonia", "tag": "🇪🇪 Estonia" }] },
        ] })));
        assert_eq!(vpn.picker_label(), ("🇪🇪 Estonia".to_string(), true));
        // A new subscription forgets the old provider's words.
        assert!(vpn.receive_status(Ok(json!({ "subscription_revision": 5 }))));
        assert!(vpn.groups.is_empty());
    }

    #[test]
    #[ignore = "read only a local VPN server view on stdin, not an installed application"]
    fn picker_accepts_private_backend_view() {
        use std::io::Read;
        let mut bytes=Vec::new();
        std::io::stdin().take(2*1024*1024).read_to_end(&mut bytes).unwrap();
        let data:Value=serde_json::from_slice(&bytes).unwrap();
        let expected=data["groups"].as_array().unwrap().iter().map(|g|g["servers"].as_array().unwrap().len()).sum::<usize>();
        let mut vpn=Vpn { visible:true,..Vpn::default() };
        assert!(vpn.receive_status(Ok(json!({"subscription_revision":1,"skippedServers":0}))));
        assert!(vpn.receive_servers(1,Ok(data)).is_none());
        let keys=vpn.groups.iter().flat_map(|g|vpn.ordered(&g.keys)).collect::<Vec<_>>();
        assert_eq!(vpn.servers.as_ref().map(Vec::len),Some(expected));
        assert_eq!(keys.len(),expected);
        assert_eq!(vpn.names.len(),expected);
        for key in keys {
            vpn.selected=Some(key.clone());
            let (label,enabled)=vpn.picker_label();
            assert!(enabled && !label.is_empty() && label==vpn.name(&key));
        }
        println!("PICKER_COUNT={expected}");
    }

    #[test]
    fn background_refresh_replaces_the_old_menu_even_when_the_url_is_unchanged() {
        let mut vpn = Vpn { visible: true, ..Vpn::default() };
        let status = |generation: u64| json!({"subscription_revision": 5, "servers_generation": generation});
        let mut cache = list(&["cached"]);
        cache["servers_generation"] = json!(1);
        assert!(vpn.receive_status(Ok(status(1))));
        vpn.receive_servers(5, Ok(cache.clone()));
        vpn.menu = true;
        assert!(vpn.receive_status(Ok(status(2))));
        assert!(!vpn.menu && vpn.servers.is_none() && vpn.names.is_empty());
        vpn.receive_servers(5, Ok(cache));
        assert!(vpn.servers.is_none());
        let mut fresh = list(&["cached", "new"]);
        fresh["servers_generation"] = json!(2);
        vpn.receive_servers(5, Ok(fresh));
        assert!(!vpn.receive_status(Ok(status(1))));
        assert!(!vpn.receive_status(Ok(status(2))));
        assert_eq!(vpn.servers.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn a_changed_subscription_reloads_the_visible_picker_and_discards_old_replies() {
        let mut vpn = Vpn { visible: true, ..Vpn::default() };
        assert!(vpn.receive_status(Ok(json!({ "subscription_revision": 1 }))));
        vpn.receive_servers(1, Ok(list(&["old"])));
        vpn.menu = true;
        vpn.pinging = true;
        vpn.pings = Some(HashMap::from([("old".into(), Ping { ok: true, ms: Some(20) })]));
        assert!(vpn.menu_is_current(1));

        assert!(vpn.receive_status(Ok(json!({
            "subscription_revision": 2, "selected_tag": "old", "connected": true,
        }))));
        assert!(vpn.servers.is_none());
        assert!(vpn.selected.is_none());
        assert!(vpn.pings.is_none());
        assert!(!vpn.menu);
        assert!(!vpn.pinging);

        vpn.loading = true;
        vpn.pinging = true;
        assert!(!vpn.receive_status(Ok(json!({ "subscription_revision": 1, "connected": false }))));
        assert!(vpn.connected());
        vpn.receive_servers(1, Ok(list(&["old"])));
        vpn.receive_servers(1, Err("old request failed".into()));
        assert!(vpn.loading);
        assert!(vpn.servers.is_none());
        assert!(!vpn.failed);
        assert!(!vpn.finish_ping(1));
        assert!(vpn.pinging);

        vpn.receive_servers(2, Ok(list(&["new"])));
        assert!(!vpn.loading);
        assert_eq!(vpn.selected.as_deref(), Some("new"));
        vpn.menu = true;
        assert!(!vpn.menu_is_current(1));
        assert!(vpn.menu_is_current(2));
        assert!(vpn.finish_ping(2));
        assert!(!vpn.pinging);
        assert!(!vpn.receive_status(Ok(json!({ "subscription_revision": 2, "selected_tag": "old" }))));
        assert!(vpn.menu);
        assert_eq!(vpn.selected.as_deref(), Some("new"));
    }

    #[test]
    fn a_cold_picker_recovers_at_revision_zero_and_defers_loading_when_hidden() {
        let mut vpn = Vpn { visible: true, ..Vpn::default() };
        assert!(!vpn.receive_status(Err("status unavailable".into())));
        assert!(vpn.failed);
        assert!(!vpn.receive_status(Ok(json!({ "subscription_revision": null }))));
        assert!(vpn.failed);
        assert!(vpn.receive_status(Ok(json!({ "subscription_revision": 0 }))));
        assert!(!vpn.failed);
        vpn.receive_servers(0, Err("list unavailable".into()));
        assert!(!vpn.receive_status(Ok(json!({ "subscription_revision": 0 }))));
        assert!(vpn.failed);

        vpn.visible = false;
        assert!(!vpn.receive_status(Ok(json!({ "subscription_revision": 1 }))));
        assert!(!vpn.failed);
        assert!(vpn.servers.is_none());
        vpn.visible = true;
        assert!(vpn.receive_status(Ok(json!({ "subscription_revision": 1 }))));
    }
}
