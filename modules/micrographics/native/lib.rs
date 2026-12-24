//! Micrographics native half (`r[modules.vertical-slice]`): ambient typography flow
//! routed around desktop widgets on the Rune host (`unidtk_shell::widget`).
//!
//! Subscribes to `weather-update`, `system-volume`, and `network-changed`; wakes only on
//! minute / staleness / forecast-hour boundaries (never 1 Hz at idle, `r[shell.wake-schedule]`);
//! redraws only when visible data changes (`r[shell.redraw-on-change]`).

mod composition;
mod glyphs;
mod render;
mod settings;

use std::cell::{Cell, RefCell};

use rune::el::{Drag, El, Phase};
use serde_json::{json, Value};
use unidtk_mod_micrographics::{WeatherSnapshot, FRESH_FOR, LOCATION_FOR};
use unidtk_shell::widget::{online, Act, Init, LocalTime, Placement, Theme, View, Widget, WidgetType};

use crate::composition::{Style, VolumeState, SCALE_MAX, SCALE_MIN};
use crate::render::CachedLayout;

pub static WIDGET: WidgetType = WidgetType {
    id: "micrographics",
    events: &["weather-update", "system-volume", "network-changed"],
    make,
    settings: Some(settings::make),
    overlay_only: false,
};

const RETRY_DELAYS_SECS: [f64; 3] = [0.25, 1.0, 3.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutMode {
    Bare,
    Panel,
    Pills,
}

impl LayoutMode {
    pub fn from_theme(theme: &Theme) -> LayoutMode {
        match theme.look_str("mgLayout") {
            Some("pills") => LayoutMode::Pills,
            Some("panel") => LayoutMode::Panel,
            _ => LayoutMode::Bare,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ArrangeDraft {
    anchor: (f32, f32),
    scale: f32,
    style: Style,
    dirty_pos: bool,
    dirty_settings: bool,
}

#[derive(Clone, Copy, Debug)]
enum DragKind {
    Anchor { start_anchor: (f32, f32), dx: f32, dy: f32 },
    Scale { start_scale: f32, start_w: f32, start_h: f32 },
}

pub struct Micrographics {
    id: String,
    anchor: (f32, f32),
    scale: f32,
    style: Style,
    arrange_draft: Option<ArrangeDraft>,
    drag: Option<DragKind>,
    pub(crate) weather: Option<WeatherSnapshot>,
    pub(crate) volume: Option<VolumeState>,
    pub(crate) online: bool,
    pub(crate) location_pending: bool,
    /// Cold-start `weather_current` retry step (`0..3` pending, `None` settled).
    retry_step: Option<usize>,
    /// Tracks the last tick's unix minute so `tick()` only redraws when display changes.
    last_tick_key: Option<(i64, bool, bool, u32)>,
    pub(crate) cache: RefCell<Option<CachedLayout>>,
    pub(crate) overflow_rect: Cell<Option<Placement>>,
    pub(crate) content_max_scroll: Cell<f32>,
    scroll_y: f32,
}

fn parse_record(record: &Value) -> ((f32, f32), f32, Style) {
    let x = record.get("x").and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(28.0) as f32;
    let y = record.get("y").and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(28.0) as f32;
    let scale = record
        .get("mgScale")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| (n as f32).clamp(SCALE_MIN, SCALE_MAX))
        .unwrap_or(1.0);
    let style = Style::parse(record.get("mgStyle").and_then(Value::as_str));
    ((x, y), scale, style)
}

fn parse_volume(value: &Value) -> Option<VolumeState> {
    let level = value.get("level")?.as_f64()?.clamp(0.0, 100.0).round() as u8;
    let muted = value.get("muted").and_then(Value::as_bool).unwrap_or(false);
    Some(VolumeState { level, muted })
}

fn make(init: &Init<'_>) -> Box<dyn Widget> {
    let (anchor, scale, style) = parse_record(init.record);
    Box::new(Micrographics {
        id: init.id.to_string(),
        anchor,
        scale,
        style,
        arrange_draft: None,
        drag: None,
        weather: None,
        volume: None,
        online: online(),
        location_pending: false,
        retry_step: None,
        last_tick_key: None,
        cache: RefCell::new(None),
        overflow_rect: Cell::new(None),
        content_max_scroll: Cell::new(0.0),
        scroll_y: 0.0,
    })
}

impl Micrographics {
    pub(crate) fn effective_anchor(&self) -> (f32, f32) {
        self.arrange_draft.map_or(self.anchor, |d| d.anchor)
    }

    pub(crate) fn effective_scale(&self) -> f32 {
        self.arrange_draft.map_or(self.scale, |d| d.scale)
    }

    pub(crate) fn effective_style(&self) -> Style {
        self.arrange_draft.map_or(self.style, |d| d.style)
    }

    pub(crate) fn drag_offset(&self) -> (f32, f32) {
        match self.drag {
            Some(DragKind::Anchor { dx, dy, .. }) => (dx, dy),
            _ => (0.0, 0.0),
        }
    }

    pub(crate) fn is_dragging(&self) -> bool {
        matches!(self.drag, Some(DragKind::Anchor { .. }))
    }

    fn ensure_draft(&mut self) -> &mut ArrangeDraft {
        let (anchor, scale, style) = (self.anchor, self.scale, self.style);
        self.arrange_draft.get_or_insert(ArrangeDraft {
            anchor,
            scale,
            style,
            dirty_pos: false,
            dirty_settings: false,
        })
    }

    fn fetch_weather(&mut self, act: &mut Act<'_>) {
        act.call::<Micrographics>("weather_current", json!({}), |mg, result, act| match result {
            Ok(val) => {
                if let Ok(snap) = serde_json::from_value::<WeatherSnapshot>(val) {
                    mg.retry_step = None;
                    if mg.weather.as_ref() != Some(&snap) {
                        mg.weather = Some(snap);
                        act.redraw();
                    }
                }
            }
            Err(_) => {
                // Module may still be starting up; schedule bounded retry (`widget.js:366`).
                mg.retry_step = match mg.retry_step {
                    None => Some(0),
                    Some(i) if i + 1 < RETRY_DELAYS_SECS.len() => Some(i + 1),
                    Some(_) => None,
                };
            }
        });
    }

    fn fetch_volume(&mut self, act: &mut Act<'_>) {
        act.call::<Micrographics>("get_system_volume", json!({}), |mg, result, act| {
            if let Ok(val) = result {
                if let Some(vol) = parse_volume(&val) {
                    if mg.volume != Some(vol) {
                        mg.volume = Some(vol);
                        act.redraw();
                    }
                }
            }
        });
    }

    pub(crate) fn cycle_style(&mut self, act: &mut Act<'_>) {
        let next = self.effective_style().next();
        let draft = self.ensure_draft();
        draft.style = next;
        draft.dirty_settings = true;
        act.redraw();
    }

    pub(crate) fn request_location(&mut self, act: &mut Act<'_>) {
        if self.location_pending {
            return;
        }
        self.location_pending = true;
        act.redraw();
        act.call::<Micrographics>("weather_location_request", json!({}), |mg, result, act| {
            mg.location_pending = false;
            if let Err(err) = result {
                act.error(format!("Не удалось запросить геолокацию: {err}"));
            }
            act.redraw();
        });
    }

    pub(crate) fn on_anchor_drag(&mut self, drag: &mut Drag, act: &mut Act<'_>) {
        match drag.phase {
            Phase::Down => {
                let start_anchor = self.effective_anchor();
                self.drag = Some(DragKind::Anchor { start_anchor, dx: 0.0, dy: 0.0 });
                act.redraw();
            }
            Phase::Move => {
                if let Some(DragKind::Anchor { dx, dy, .. }) = self.drag.as_mut() {
                    *dx = drag.dx;
                    *dy = drag.dy;
                    act.redraw();
                }
            }
            Phase::Up => {
                let finished = self.drag.take();
                if let Some(DragKind::Anchor { start_anchor, dx, dy }) = finished {
                    if !drag.cancelled() && (dx.abs() > 0.5 || dy.abs() > 0.5) {
                        let (max_x, max_y) = self
                            .cache
                            .borrow()
                            .as_ref()
                            .map(|c| {
                                (
                                    (f32::from_bits(c.key.area_w_bits) - 64.0).max(8.0),
                                    (f32::from_bits(c.key.area_h_bits) - 40.0).max(8.0),
                                )
                            })
                            .unwrap_or((1160.0, 624.0));
                        let next_x = (start_anchor.0 + dx).clamp(8.0, max_x).round();
                        let next_y = (start_anchor.1 + dy).clamp(8.0, max_y).round();
                        let draft = self.ensure_draft();
                        draft.anchor = (next_x, next_y);
                        draft.dirty_pos = true;
                    }
                    act.redraw();
                }
            }
        }
    }

    pub(crate) fn on_scale_drag(&mut self, drag: &mut Drag, act: &mut Act<'_>) {
        match drag.phase {
            Phase::Down => {
                let start_scale = self.effective_scale();
                let (start_w, start_h) = self
                    .cache
                    .borrow()
                    .as_ref()
                    .map(|c| (c.route.layout.w.max(60.0), c.route.layout.h.max(36.0)))
                    .unwrap_or((300.0, 120.0));
                self.drag = Some(DragKind::Scale { start_scale, start_w, start_h });
                act.redraw();
            }
            Phase::Move => {
                if let Some(DragKind::Scale { start_scale, start_w, start_h }) = self.drag {
                    let denom = (start_w * start_w + start_h * start_h).max(1.0);
                    let ratio = (1.0 + (drag.dx * start_w + drag.dy * start_h) / denom).max(0.1);
                    let next = ((start_scale * ratio).clamp(SCALE_MIN, SCALE_MAX) * 100.0).round() / 100.0;
                    let draft = self.ensure_draft();
                    if (draft.scale - next).abs() > 0.005 {
                        draft.scale = next;
                        draft.dirty_settings = true;
                        act.redraw();
                    }
                }
            }
            Phase::Up => {
                if let Some(DragKind::Scale { start_scale, .. }) = self.drag.take() {
                    if drag.cancelled() {
                        if let Some(draft) = self.arrange_draft.as_mut() {
                            draft.scale = start_scale;
                        }
                    }
                    act.redraw();
                }
            }
        }
    }

    /// Time-derived key used by `tick()` to avoid full-desk redraws when nothing visible changed.
    fn time_display_key(&self, now: &LocalTime) -> (i64, bool, bool, u32) {
        let minute = now.unix_secs.div_euclid(60);
        let weather_stale = self.weather.as_ref().is_some_and(|w| {
            w.weather_available && composition::freshness(w, now.unix_secs).stale
        });
        let ip_stale = self.weather.as_ref().and_then(|w| w.ip_location.as_ref()).is_some_and(|ip| {
            ip.stale || ip.resolved_at == 0 || (now.unix_secs - ip.resolved_at as i64) > LOCATION_FOR as i64
        });
        let day_pct = self
            .weather
            .as_ref()
            .and_then(|w| match (w.sunrise_at, w.sunset_at) {
                (Some(r), Some(s)) if r > 0 && s > r => {
                    let frac = ((now.unix_secs as f64 - r as f64) / (s - r) as f64).clamp(0.0, 1.0);
                    Some((frac * 100.0).floor() as u32)
                }
                _ => None,
            })
            .unwrap_or(u32::MAX);
        (minute, weather_stale, ip_stale, day_pct)
    }

    /// Computes seconds until the next wall-clock transition (retry, minute boundary, staleness
    /// threshold, or forecast hour boundary). Never wakes at 1 Hz during idle.
    fn next_wake_secs(&self, now: &LocalTime) -> Option<f64> {
        let mut secs = now.to_next_minute();
        if let Some(step) = self.retry_step {
            if let Some(&delay) = RETRY_DELAYS_SECS.get(step) {
                secs = secs.min(delay);
            }
        }
        if let Some(w) = &self.weather {
            let now_u = now.unix_secs;
            if w.weather_available && w.observed_at > 0 && !w.stale {
                let stale_at = w.observed_at as i64 + FRESH_FOR as i64 + 1;
                if stale_at > now_u {
                    secs = secs.min((stale_at - now_u) as f64 + 0.05);
                }
            }
            if let Some(ip) = &w.ip_location {
                if ip.resolved_at > 0 && !ip.stale {
                    let ip_stale_at = ip.resolved_at as i64 + LOCATION_FOR as i64 + 1;
                    if ip_stale_at > now_u {
                        secs = secs.min((ip_stale_at - now_u) as f64 + 0.05);
                    }
                }
            }
        }
        Some(secs.max(0.05))
    }
}

impl Widget for Micrographics {
    fn sync(&mut self, record: &Value) {
        let (anchor, scale, style) = parse_record(record);
        self.anchor = anchor;
        self.scale = scale;
        self.style = style;
        // Drop committed arrange draft once the authoritative layout arrives (unless still dragging).
        if self.drag.is_none() {
            self.arrange_draft = None;
        }
    }

    fn is_ambient(&self) -> bool {
        true
    }

    fn clear_chrome(&self) -> Option<bool> {
        Some(true)
    }

    fn content(&self, v: &View<'_>) -> Option<El> {
        Some(render::view(self, v))
    }

    fn on_connected(&mut self, act: &mut Act<'_>) {
        self.online = online();
        self.retry_step = None;
        self.fetch_weather(act);
        self.fetch_volume(act);
    }

    fn on_gap(&mut self, event: &str, act: &mut Act<'_>) {
        match event {
            "weather-update" => self.fetch_weather(act),
            "system-volume" => self.fetch_volume(act),
            "network-changed" => {
                let next = online();
                if next != self.online {
                    self.online = next;
                    act.redraw();
                }
            }
            _ => {}
        }
    }

    fn on_event(&mut self, name: &str, payload: &Value, _snapshot: bool, act: &mut Act<'_>) {
        match name {
            "weather-update" => {
                if let Ok(snap) = serde_json::from_value::<WeatherSnapshot>(payload.clone()) {
                    self.retry_step = None;
                    if self.weather.as_ref() != Some(&snap) {
                        self.weather = Some(snap);
                        act.redraw();
                    }
                }
            }
            "system-volume" => {
                if let Some(vol) = parse_volume(payload) {
                    if self.volume != Some(vol) {
                        self.volume = Some(vol);
                        act.redraw();
                    }
                }
            }
            "network-changed" => {
                let next = online();
                if next != self.online {
                    self.online = next;
                    act.redraw();
                }
            }
            _ => {}
        }
    }

    fn wake(&self, now: &LocalTime) -> Option<f64> {
        self.next_wake_secs(now)
    }

    fn tick(&mut self, now: &LocalTime, act: &mut Act<'_>) -> bool {
        if self.retry_step.is_some() {
            self.fetch_weather(act);
        }
        let key = self.time_display_key(now);
        if self.last_tick_key == Some(key) {
            return false;
        }
        self.last_tick_key = Some(key);
        true
    }

    fn ambient_wheel_contains(&self, x: f32, y: f32) -> bool {
        let Some(rect) = self.overflow_rect.get() else { return false };
        x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h
    }

    fn wheel(&mut self, notches: i32, touchpad: bool, act: &mut Act<'_>) -> bool {
        let max_scroll = self.content_max_scroll.get();
        if max_scroll <= 0.5 {
            return false;
        }
        let dir = if touchpad { notches as f32 } else { -(notches as f32) };
        let next = (self.scroll_y + dir * 48.0).clamp(0.0, max_scroll);
        if (next - self.scroll_y).abs() < 0.5 {
            return false;
        }
        self.scroll_y = next;
        act.tx.scroll_to(format!("hit:mg-scroll:{}", self.id), 0.0, next);
        true
    }

    fn arrange_commit_ops(&self, _area: Placement) -> Option<Vec<Value>> {
        let draft = self.arrange_draft?;
        let mut ops = Vec::new();
        if draft.dirty_pos {
            ops.push(json!({
                "op": "position",
                "id": self.id,
                "x": draft.anchor.0.round(),
                "y": draft.anchor.1.round(),
            }));
        }
        if draft.dirty_settings {
            ops.push(json!({
                "op": "settings",
                "id": self.id,
                "mgScale": ((draft.scale as f64) * 100.0).round() / 100.0,
                "mgStyle": draft.style.as_str(),
            }));
        }
        (!ops.is_empty()).then_some(ops)
    }

    fn arrange_cancel(&mut self) {
        self.arrange_draft = None;
        self.drag = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_parsing_handles_existing_saved_config() {
        let rec = json!({
            "mgScale": 1,
            "mgStyle": "outline",
            "x": 204.5,
            "y": 44.25
        });
        assert_eq!(parse_record(&rec), ((204.5, 44.25), 1.0, Style::Outline));
        assert_eq!(parse_record(&json!({})), ((28.0, 28.0), 1.0, Style::Mechanical));
        assert_eq!(parse_record(&json!({ "mgScale": 10.0, "mgStyle": "symbols" })), ((28.0, 28.0), SCALE_MAX, Style::Symbols));
    }

    #[test]
    fn wake_sleeps_until_minute_boundary_never_one_hertz() {
        let widget = make(&Init { id: "micrographics", record: &json!({}) });
        let now = LocalTime { s: 10, nanos: 0, unix_secs: 1_791_028_810, ..Default::default() };
        let due = widget.wake(&now).expect("wake scheduled");
        assert!(due > 49.0 && due < 51.0, "idle wake should land on minute boundary, got {due}s");
    }

    #[test]
    fn arrange_commit_emits_only_anchor_and_settings_without_w_h_or_anchor_pin() {
        let mut mg = Micrographics {
            id: "micrographics".into(),
            anchor: (20.0, 20.0),
            scale: 1.0,
            style: Style::Mechanical,
            arrange_draft: Some(ArrangeDraft {
                anchor: (120.0, 48.0),
                scale: 1.35,
                style: Style::Symbols,
                dirty_pos: true,
                dirty_settings: true,
            }),
            drag: None,
            weather: None,
            volume: None,
            online: true,
            location_pending: false,
            retry_step: None,
            last_tick_key: None,
            cache: RefCell::new(None),
            overflow_rect: Cell::new(None),
            content_max_scroll: Cell::new(0.0),
            scroll_y: 0.0,
        };
        let ops = mg.arrange_commit_ops(Placement { x: 28.0, y: 28.0, w: 1224.0, h: 664.0 }).expect("commit ops");
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], json!({ "op": "position", "id": "micrographics", "x": 120.0, "y": 48.0 }));
        assert!(ops[0].get("w").is_none() && ops[0].get("h").is_none() && ops[0].get("anchor").is_none());
        assert_eq!(ops[1], json!({ "op": "settings", "id": "micrographics", "mgScale": 1.35, "mgStyle": "symbols" }));

        mg.arrange_cancel();
        assert!(mg.arrange_commit_ops(Placement { x: 28.0, y: 28.0, w: 1224.0, h: 664.0 }).is_none());
    }

    #[test]
    fn layout_mode_follows_theme_look_option() {
        assert_eq!(LayoutMode::from_theme(&Theme::nothing_classic()), LayoutMode::Bare);
        assert_eq!(LayoutMode::from_theme(&Theme::sea_glass()), LayoutMode::Pills);
        let panel = Theme::normalize(&json!({ "id": "nothing-dark", "schemaVersion": 5, "mgLayout": "panel" }));
        assert_eq!(LayoutMode::from_theme(&panel), LayoutMode::Panel);
    }
}
