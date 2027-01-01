//! The desk the host draws and what a person does on it: the cards the kernel's layout places
//! (`desk_cards.rs`), each module's widget behind the contract (`widget.rs`), the one surface
//! morph (`surface.rs`), the theme they are painted with (the stored one, or a draft while the
//! menu edits it), the menu (`menu.rs`), arrange mode (`arrange.rs`) and the toast. `host.rs`
//! owns the window, the kernel link and the inspector; this file owns the state they serve.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rune::el::{col, el, text, El};
use rune::{Color, Image, ImageCache, Pixels, TextEdit, Tx};
use serde_json::{json, Value};

use crate::arrange::{self, Arrange, Edge};
use crate::card::{self, Header, BODY_W, BODY_X, BODY_Y, OPEN_MAX, OPEN_WIDTH};
use crate::controls::{self, ButtonKind, Look};
use crate::desk::{Layout, LocalTime, Placement};
use crate::desk_cards::{self, Card, Desk};
use crate::inspector::Inspector;
use crate::menu::{self, Menu, MenuHost};
use crate::surface::{Morph, Pose};
use crate::theme::Theme;
use crate::toast::Toasts;
use crate::widget::{Act, Dock, Init, LocalMorphKind, Op, Reply, SurfaceSize, View, Widget, WidgetType};

/// `.app-shell { padding: 28px }`: the widgets' canvas (`#widgets`) lies 28 points inside the
/// window on every side. Records are in the canvas's coordinates and anchor to its corners.
pub(crate) const DESK_INSET: f32 = 28.0;
/// Wheel units in one notch (`WHEEL_DELTA`), as `wheelNotches` counts them.
const WHEEL_NOTCH: f32 = 120.0;

/// Desk insets `[top, right, bottom, left]` from the window's safe-area insets: the system's own
/// furniture keeps its room, so no card and no ambient run is drawn under the Android status bar
/// or under the navigation bar and the App Drawer pill that sits in front of it.
///
/// Pure and platform-free so the mapping is checked on any host
/// (`desk_insets_follow_the_safe_area`); only Android has insets to give.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
fn desk_insets_from_safe_area([top, right, bottom, left]: [f32; 4]) -> [f32; 4] {
    // The gesture bar plus the dock pill (`AppDrawer::pill_rect`: 38 pt tall, 14 pt above the
    // bar) need more room at the bottom than the bar alone reports.
    [
        DESK_INSET.max(top + 12.0),
        DESK_INSET.max(right + 8.0),
        DESK_INSET.max(bottom + 58.0),
        DESK_INSET.max(left + 8.0),
    ]
}

/// `wheelNotches`: the whole notches in `carry + delta`, and what is left over for the next turn.
fn take_notches(carry: f32, delta: f32) -> (i32, f32) {
    let travel = carry + delta;
    let notches = (travel / WHEEL_NOTCH).trunc();
    (notches as i32, travel - notches * WHEEL_NOTCH)
}

/// One widget on the desk: its type, the widget, and a generation that tells it from a widget
/// made later under the same id (an answer for the old one is dropped).
pub(crate) struct Slot {
    gen: u64,
    ty: &'static WidgetType,
    widget: Box<dyn Widget>,
    /// It is on screen as a surface (its own, or its host's).
    visible: bool,
    /// When its next wake is due.
    due: Option<Instant>,
}

enum StartupData {
    /// Waiting for both the window (GPU ready) and the supervisor's `Start` handshake.
    /// Pre-spawning the host overlaps DX12 startup with kernel module init, so the 750 ms
    /// snapshot deadline must not begin until both gates have cleared.
    AwaitingReady { window: bool, supervisor: bool },
    Waiting(Instant),
    Released,
}

/// Decoded shortcut icon pixels kept alongside the GPU handle so monochrome theme tints
/// can be generated on demand without re-fetching from the kernel.
#[derive(Clone)]
pub(crate) struct CachedIcon {
    w: u32,
    h: u32,
    rgba: Arc<[u8]>,
    color: Pixels,
}

fn icon_cache_key(target: &str, icon: &str) -> String {
    if icon.is_empty() {
        target.to_string()
    } else {
        format!("{target}\0{icon}")
    }
}

/// Detail-preserving monochrome tint of an RGBA icon onto `tint` (`r[theme.tokens-only]`,
/// `r[theme.contrast]`): dark icons stay legible on dark surfaces and light icons stay
/// legible on light surfaces while keeping internal shapes recognizable.
fn tint_mono_rgba(rgba: &[u8], tint: Color) -> Vec<u8> {
    let tr = (tint.r.clamp(0.0, 1.0) * 255.0).round();
    let tg = (tint.g.clamp(0.0, 1.0) * 255.0).round();
    let tb = (tint.b.clamp(0.0, 1.0) * 255.0).round();
    let tint_luma = 0.2126 * tint.r + 0.7152 * tint.g + 0.0722 * tint.b;
    let light_ink = tint_luma >= 0.5;
    let ta = tint.a.clamp(0.0, 1.0);
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        let a = px[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let l = (0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32) / 255.0;
        let (r, g, b) = if light_ink {
            let shade = 0.45 + 0.55 * l;
            (tr * shade, tg * shade, tb * shade)
        } else {
            let lift = 0.42 * l;
            (
                tr + (255.0 - tr) * lift,
                tg + (255.0 - tg) * lift,
                tb + (255.0 - tb) * lift,
            )
        };
        let out_a = ((a as f32) * ta).round().clamp(0.0, 255.0) as u8;
        out.push(r.round().clamp(0.0, 255.0) as u8);
        out.push(g.round().clamp(0.0, 255.0) as u8);
        out.push(b.round().clamp(0.0, 255.0) as u8);
        out.push(out_a);
    }
    out
}

type HostPickFinish = Box<dyn FnOnce(&mut Host, Result<Option<String>, String>, &mut Tx) + Send>;

struct ActiveFilePick {
    id: u64,
    picker_widget: String,
    finish: HostPickFinish,
}

/// The desk: the app state Rune's handlers receive.
pub struct Host {
    pub(crate) inspector: Arc<Inspector>,
    /// The window is on screen (`App::on_visibility`); off screen no widget timer runs.
    pub(crate) window_shown: bool,
    /// Present only during the bounded, explicitly requested redraw measurement.
    pub(crate) redraw_probe: Option<crate::redraw_probe::RedrawProbe>,
    /// Whether the active redraw probe temporarily overrides OS window occlusion (`bench --force`).
    pub(crate) probe_forced: bool,
    /// The latest desk received from the kernel, or the startup fallback.
    pub(crate) layout: Option<Layout>,
    /// Until the layout and both lists are available, or the one startup deadline passes.
    startup_data: StartupData,
    show_requested: bool,
    pub(crate) time: LocalTime,
    pub(crate) canvas: (f32, f32),
    /// Physical pixels per point; images are made in device pixels.
    pub(crate) scale: f32,
    pub(crate) grain: Pixels,
    /// What `grain` was made for: width and height in pixels, and the strength's bits.
    pub(crate) grain_made_for: Option<(u32, u32, u32)>,
    /// The widget types the binary registered.
    pub(crate) types: &'static [&'static WidgetType],
    pub(crate) widgets: BTreeMap<String, Slot>,
    /// The last payload of each kernel event the types subscribed to. A state event's catch-up
    /// comes once, at subscribe, usually before the layout has made any widget; a widget made
    /// later is given it from here.
    sticky: HashMap<String, Value>,
    /// The wheel travel a widget has not yet turned into a whole notch.
    wheel_carry: HashMap<String, f32>,
    next_gen: u64,
    /// What the widgets were last made from: the layout's run and revision, the switched-off.
    synced: Option<(String, u64, Vec<String>)>,
    /// The card open as its surface; one at a time (`r[motion.widget-integrity]`).
    pub(crate) open: Option<String>,
    /// The surfaces open or folding, the last drawn on top.
    pub(crate) morphs: Vec<Morph>,
    /// Widget-owned inner popups and view transitions (menus, dialogs, pane switches),
    /// stepped by the same poll loop as the card surfaces.
    pub(crate) local_morphs: Vec<crate::surface::LocalMorph>,
    /// A morph ran on the last poll: the next one draws its end.
    morphing: bool,
    pub(crate) motion: crate::motion::Motion,
    pub(crate) menu: Menu,
    pub(crate) toasts: Toasts<Host>,
    /// The theme record shown while the menu edits it, before the kernel has it.
    pub(crate) draft: Option<Value>,
    /// Monotonic revision bumped whenever the effective theme changes (`theme_rev` on `View`).
    pub(crate) theme_rev: u64,
    pub(crate) arrange: Option<Arrange>,
    /// After arrange mode ends, the desk takes no press for one motion step.
    pub(crate) settling_until: Option<Instant>,
    /// Where arrange mode left the cards, held until the layout that stores it (or the
    /// snapshot Cancel restores) arrives, so a card does not go back to its old record in
    /// between and then move again; the revision is the one `desk_apply` answered with.
    pub(crate) left_drafts: Option<(BTreeMap<String, Placement>, Option<u64>)>,
    /// The handle the host's own callbacks come back through.
    pub(crate) ui: Arc<OnceLock<rune::AppHandle<Host>>>,
    pub(crate) images: Option<ImageCache>,
    pub(crate) svgs: RefCell<HashMap<(String, u32), Image>>,
    pub(crate) icons: RefCell<HashMap<String, Option<CachedIcon>>>,
    pub(crate) mono_icons: RefCell<HashMap<(String, String, u8), Pixels>>,
    /// Shortcut icons `(target, icon_hint)` the view asked for that the poll has not requested yet.
    pub(crate) wanted_icons: RefCell<Vec<(String, String)>>,
    /// How many `shortcut_icon` commands are in flight; kept below the kernel's four long-command slots.
    icons_in_flight: Cell<usize>,
    pub(crate) folder_menu: Option<desk_cards::FolderMenu>,
    pub(crate) rename: Option<desk_cards::Rename>,
    pub(crate) shortcut_drag: Option<desk_cards::ShortcutDrag>,
    /// The host under a card dragged in arrange mode, and whether it would take it.
    pub(crate) nest_mark: Option<(String, bool)>,
    /// What a text field of a dismissed widget or settings pane edits.
    pub(crate) scratch: TextEdit,
    /// Drawn rectangles of the arrange island and its "+ Виджет" button, for popup origins.
    pub(crate) arrange_bar_rect: rune::Live<[f32; 4]>,
    pub(crate) arrange_add_rect: rune::Live<[f32; 4]>,
    /// The clicked shortcut's rectangle and radius for the next Explorer open (Win+E has none).
    pub(crate) pending_explorer_origin: Option<(Placement, f32)>,
    /// Active in-shell modal file/folder picker overlay stacked above cards and side menu.
    file_pick: Option<ActiveFilePick>,
    /// Picker widget id kept above the side menu while its close morph finishes folding.
    closing_picker: Option<String>,
    next_pick_id: u64,
    /// Synthetic widget fixture: no live poll loop runs, so local morphs settle at once.
    pub(crate) fixture_mode: bool,
    /// The blurred wallpaper a flat card wears under its glass (`wallpaper.rs`), what it was
    /// made from (source, blur, primary display size, scale), and whether a worker is making it.
    pub(crate) backdrop: Pixels,
    pub(crate) backdrop_for: Option<(crate::wallpaper::Source, u32, (i32, i32), u32)>,
    backdrop_making: bool,
    /// Crisp half-resolution mip-chain wallpaper uploaded by `GlassCompositor` when
    /// `theme.uses_glass_shader()` is active; released as soon as the theme leaves glass mode.
    pub(crate) glass_wallpaper: Option<Arc<crate::wallpaper::GlassWallpaper>>,
    pub(crate) glass_wallpaper_for: Option<(crate::wallpaper::Source, (i32, i32))>,
    pub(crate) glass_wallpaper_making: bool,
    pub(crate) glass_wallpaper_gen: u64,
    /// Android Launcher App Drawer & live display safe-area insets `[top, right, bottom, left]`.
    #[cfg(target_os = "android")]
    pub(crate) app_drawer: crate::app_drawer::AppDrawer,
    #[cfg(target_os = "android")]
    pub(crate) safe_insets: [f32; 4],
}

impl Host {
    pub(crate) fn new(
        inspector: Arc<Inspector>,
        layout: Option<Layout>,
        canvas: (f32, f32),
        scale: f32,
        ui: Arc<OnceLock<rune::AppHandle<Host>>>,
        types: &'static [&'static WidgetType],
    ) -> Host {
        Self::new_inner(inspector, layout, canvas, scale, ui, types, true)
    }

    fn new_inner(
        inspector: Arc<Inspector>,
        layout: Option<Layout>,
        canvas: (f32, f32),
        scale: f32,
        ui: Arc<OnceLock<rune::AppHandle<Host>>>,
        types: &'static [&'static WidgetType],
        probe_native_online: bool,
    ) -> Host {
        let motion = layout.as_ref().map_or_else(|| crate::motion::Motion::new(crate::motion::Profile::Balanced, 1.0), |l| l.theme.motion());
        let mut host = Host {
            inspector,
            startup_data: if layout.is_none() {
                StartupData::AwaitingReady { window: false, supervisor: false }
            } else {
                StartupData::Released
            },
            show_requested: false,
            layout,
            time: LocalTime::now(),
            canvas,
            scale,
            grain: Pixels::new(),
            grain_made_for: None,
            types,
            widgets: BTreeMap::new(),
            window_shown: true,
            redraw_probe: None,
            probe_forced: false,
            sticky: HashMap::new(),
            wheel_carry: HashMap::new(),
            next_gen: 1,
            synced: None,
            open: None,
            morphs: Vec::new(),
            local_morphs: Vec::new(),
            morphing: false,
            motion,
            menu: Menu::default(),
            toasts: Toasts::default(),
            draft: None,
            theme_rev: 0,
            arrange: None,
            settling_until: None,
            left_drafts: None,
            ui,
            images: None,
            svgs: RefCell::new(HashMap::new()),
            icons: RefCell::new(HashMap::new()),
            mono_icons: RefCell::new(HashMap::new()),
            wanted_icons: RefCell::new(Vec::new()),
            icons_in_flight: Cell::new(0),
            folder_menu: None,
            rename: None,
            shortcut_drag: None,
            nest_mark: None,
            scratch: TextEdit::new(""),
            arrange_bar_rect: rune::Live::new([0.0; 4]),
            arrange_add_rect: rune::Live::new([0.0; 4]),
            pending_explorer_origin: None,
            file_pick: None,
            closing_picker: None,
            next_pick_id: 1,
            fixture_mode: false,
            backdrop: Pixels::new(),
            backdrop_for: None,
            backdrop_making: false,
            glass_wallpaper: None,
            glass_wallpaper_for: None,
            glass_wallpaper_making: false,
            glass_wallpaper_gen: 0,
            #[cfg(target_os = "android")]
            app_drawer: crate::app_drawer::AppDrawer::default(),
            #[cfg(target_os = "android")]
            safe_insets: [24.0, 0.0, 24.0, 0.0],
        };
        if probe_native_online {
            crate::desktop_host::refresh_online_async();
        }
        host.refresh_grain();
        host
    }

    /// Returns the real shortcut icon tinted into a crisp monochrome glyph matching `tint`,
    /// or `None` while loading / unavailable.
    pub(crate) fn shortcut_icon_mono(&self, target: &str, icon: &str, tint: Color) -> Option<Pixels> {
        let key = icon_cache_key(target, icon);
        let alpha_byte = (tint.a.clamp(0.0, 1.0) * 255.0).round() as u8;
        let mono_key = (key.clone(), tint.hex(), alpha_byte);
        if let Some(hit) = self.mono_icons.borrow().get(&mono_key) {
            return Some(hit.clone());
        }
        let _ = MenuHost::shortcut_icon(self, target, icon);
        let base = self.icons.borrow().get(&key).and_then(|v| v.clone())?;
        let tinted = tint_mono_rgba(&base.rgba, tint);
        let pixels = Pixels::new();
        pixels.set(base.w, base.h, tinted);
        let mut mono = self.mono_icons.borrow_mut();
        if mono.len() >= 192 {
            mono.clear();
        }
        mono.insert(mono_key, pixels.clone());
        Some(pixels)
    }

    pub(crate) fn note_window_ready(&mut self) {
        if let StartupData::AwaitingReady { window, supervisor } = &mut self.startup_data {
            *window = true;
            if *supervisor {
                self.startup_data = StartupData::Waiting(Instant::now() + Duration::from_millis(750));
            }
        }
    }

    pub(crate) fn note_supervisor_started(&mut self) {
        if let StartupData::AwaitingReady { window, supervisor } = &mut self.startup_data {
            *supervisor = true;
            if *window {
                self.startup_data = StartupData::Waiting(Instant::now() + Duration::from_millis(750));
            }
        }
    }

    /// The theme the desk shows: the draft while one is being edited, else the stored one.
    /// Crisp mip-chain wallpaper for `GlassCompositor`, present only while a glass theme is active.
    pub(crate) fn glass_wallpaper(&self) -> Option<&Arc<crate::wallpaper::GlassWallpaper>> {
        self.glass_wallpaper.as_ref()
    }

    pub fn theme(&self) -> Theme {
        match (&self.draft, &self.layout) {
            (Some(draft), _) => Theme::normalize(draft),
            (None, Some(layout)) => layout.theme.clone(),
            (None, None) => Theme::normalize(&Value::Null),
        }
    }

    /// Takes a layout from the kernel. True when it moves, adds or removes cards: the page sets
    /// their `left`/`top` with no transition, so the caller lands that change at once.
    pub(crate) fn accept_layout(&mut self, layout: Layout) -> bool {
        // A reply and an event can arrive in either order; the newer revision wins, and any
        // revision of a new kernel run.
        let mut moved = false;
        if self.layout.as_ref().map_or(true, |known| layout.supersedes(known)) {
            let prev_theme = self.theme();
            moved = self.layout.as_ref().is_none_or(|known| {
                ["positions", "hidden", "nested", "instances"].iter().any(|key| known.config.get(*key) != layout.config.get(*key))
            });
            // The kernel has the theme the draft showed: the stored one shows from now on.
            if self.draft.as_ref().is_some_and(|draft| crate::theme_record::normalize(draft) == crate::theme_record::normalize(&layout.config["theme"])) {
                self.draft = None;
            }
            let first_colours = layout.config.is_object()
                && layout.config["themeOverrides"].get(crate::theme_record::USER_COLOR_PRESET).is_none()
                && layout.config["colorOverrides"].get(crate::theme_record::USER_COLOR_PRESET).is_none();
            let new_run = self.layout.as_ref().map_or(true, |known| known.instance != layout.instance);
            if new_run || self.left_drafts.as_ref().is_some_and(|(_, rev)| rev.is_some_and(|rev| layout.rev >= rev)) {
                self.left_drafts = None;
            }
            self.layout = Some(layout);
            // The theme shown (a draft still being edited wins over the stored one) times
            // every motion, the morph's as the hover's.
            let next_theme = self.theme();
            if next_theme != prev_theme {
                self.theme_rev = self.theme_rev.wrapping_add(1);
            }
            self.motion = next_theme.motion();
            if new_run {
                // Only lists from this kernel run may complete the startup snapshot.
                if !matches!(self.startup_data, StartupData::Released) {
                    self.menu.disabled_modules = crate::menu::Loaded::Loading;
                    self.menu.folders = crate::menu::Loaded::Loading;
                }
                crate::menu_desk::load_lists(self);
            }
            self.refresh_grain();
            self.refresh_backdrop();
            if first_colours {
                self.deal_user_colours();
            }
        }
        moved
    }

    /// `initThemeSystem`'s first run: the user's own Sea Glass colours, dealt once and stored;
    /// applied at once when Sea Glass is the active theme.
    fn deal_user_colours(&mut self) {
        // A host without the kernel stores nothing; it draws the defaults.
        if self.inspector.outbox.lock().map_or(true, |slot| slot.is_none()) {
            return;
        }
        let Some(layout) = &self.layout else { return };
        let targets = crate::theme_record::tint_targets(crate::catalog::desk_modules().map(|m| &m.meta));
        let rolled = crate::theme_record::roll_colors(crate::theme_record::new_color_seed(), &targets);
        let mut sea = crate::theme_record::builtin(crate::theme_record::USER_COLOR_PRESET).unwrap_or_default();
        sea["palette"] = rolled["palette"].clone();
        sea["tintMap"] = rolled["tintMap"].clone();
        let sea = crate::theme_record::normalize(&sea);
        let overrides = crate::theme_record::overrides_of(&sea);
        let colours = crate::theme_record::colors_of(&sea);
        let mut ops = vec![
            json!({ "op": "theme_overrides", "id": crate::theme_record::USER_COLOR_PRESET, "value": overrides }),
            json!({ "op": "color_overrides", "id": crate::theme_record::USER_COLOR_PRESET, "value": colours }),
        ];
        let active = crate::theme_record::normalize(&layout.config["theme"]);
        if active["id"] == crate::theme_record::USER_COLOR_PRESET {
            let mut theme = active;
            theme["palette"] = rolled["palette"].clone();
            theme["tintMap"] = rolled["tintMap"].clone();
            ops.push(json!({ "op": "theme", "theme": crate::theme_record::normalize(&theme) }));
        }
        self.call("desk_apply", json!({ "ops": ops }), Box::new(|_: &mut Host, _, _: &mut Tx| {}));
    }

    fn type_of(&self, widget_type: &str) -> Option<&'static WidgetType> {
        self.types.iter().copied().find(|ty| ty.id == widget_type)
    }

    fn is_overlay_only(&self, id: &str) -> bool {
        self.widgets.get(id).is_some_and(|slot| slot.ty.overlay_only)
    }

    /// What the desk shows: the layout with the folders and the switched-off modules.
    pub(crate) fn desk(&self) -> Option<Desk> {
        let layout = self.layout.as_ref()?;
        let folders = self.menu.folders.shown().map_or(&[][..], Vec::as_slice);
        let empty = HashSet::new();
        let disabled = self.menu.disabled_modules.shown().unwrap_or(&empty);
        Some(desk_cards::desk(layout, folders, disabled, &|id| self.type_of(id).is_some()))
    }

    /// Makes, keeps and drops the widgets so they are the ones the desk shows, and tells each
    /// its record. The open card and the morphs of widgets gone go with them.
    fn sync_widgets(&mut self) -> Vec<String> {
        let Some(desk) = self.desk() else { return Vec::new() };
        let Some(layout) = self.layout.as_ref() else { return Vec::new() };
        let mut keep = HashSet::new();
        let mut made = Vec::new();
        for (id, entry) in &desk.widgets {
            let Some(ty) = self.type_of(&entry.widget_type) else { continue };
            keep.insert(id.clone());
            let record = layout.record_value(id, &entry.widget_type);
            match self.widgets.get_mut(id) {
                Some(slot) if std::ptr::eq(slot.ty, ty) => slot.widget.sync(&record),
                _ => {
                    let widget = (ty.make)(&Init { id, record: &record });
                    self.widgets.insert(id.clone(), Slot { gen: self.next_gen, ty, widget, visible: false, due: None });
                    self.next_gen += 1;
                    made.push(id.clone());
                }
            }
        }
        // Overlay-only modules (such as Explorer) have no desk tile; mount them whenever enabled
        // so they receive their subscribed kernel events and can open through `surface::Morph`.
        let disabled = self.menu.disabled_modules.shown();
        for &ty in self.types {
            if !ty.overlay_only || disabled.is_some_and(|d| d.contains(ty.id)) {
                continue;
            }
            keep.insert(ty.id.to_string());
            let record = Value::Null;
            match self.widgets.get_mut(ty.id) {
                Some(slot) if std::ptr::eq(slot.ty, ty) => slot.widget.sync(&record),
                _ => {
                    let widget = (ty.make)(&Init { id: ty.id, record: &record });
                    self.widgets.insert(ty.id.to_string(), Slot { gen: self.next_gen, ty, widget, visible: false, due: None });
                    self.next_gen += 1;
                    made.push(ty.id.to_string());
                }
            }
        }
        self.widgets.retain(|id, _| keep.contains(id));
        if self.open.as_ref().is_some_and(|open| desk.card(open).is_none() && !self.is_overlay_only(open)) {
            self.open = None;
            self.inspector.surface_epoch.fetch_add(1, Ordering::AcqRel);
        }
        let widgets = &self.widgets;
        self.morphs.retain(|m| {
            desk.card(&m.id).is_some()
                || widgets.get(&m.id).is_some_and(|slot| slot.ty.overlay_only)
        });
        self.local_morphs.retain(|m| widgets.contains_key(&m.owner));
        if self.closing_picker.as_ref().is_some_and(|id| !widgets.contains_key(id)) {
            self.closing_picker = None;
        }
        if let Some(session) = self.arrange.as_mut() {
            session.drafts.retain(|id, _| desk.card(id).is_some());
        }
        if self.menu.highlight.as_ref().is_some_and(|id| !desk.widgets.contains_key(id)) {
            self.menu.highlight = None;
        }
        made
    }

    /// The last payloads of the events a just-made widget's type asked for, as the catch-up frame
    /// a subscribe replays (`snapshot`).
    fn replay_events(&mut self, made: &[String], tx: &mut Tx) {
        for id in made {
            let Some(ty) = self.widgets.get(id).map(|slot| slot.ty) else { continue };
            for &event in ty.events {
                if let Some(payload) = self.sticky.get(event).cloned() {
                    self.with_dyn(id, tx, |widget, act| widget.on_event(event, &payload, true, act));
                }
            }
        }
    }

    /// The widgets' canvas in the window (`#widgets`): what records are relative to.
    ///
    /// `[top, right, bottom, left]` from each window edge. A desktop window is ours alone, so the
    /// desk is `DESK_INSET` from every side. An Android window is not: the system draws the status
    /// bar over its top and the gesture bar with the App Drawer pill over its bottom, which Rune
    /// reports as its `safe_area` insets (`r[desk.positions]`). A desk that ignores them puts the
    /// first row of every widget — Micrographics' date run included — under the status bar, where
    /// it is clipped, and the bottom row under the navigation bar. Records stay area-relative, so
    /// a later inset change moves cards without resetting them (`r[desk.relayout-not-reset]`).
    fn desk_insets(&self) -> [f32; 4] {
        #[cfg(target_os = "android")]
        {
            desk_insets_from_safe_area(self.safe_insets)
        }
        #[cfg(not(target_os = "android"))]
        {
            [DESK_INSET; 4]
        }
    }

    pub(crate) fn desk_area(&self) -> Placement {
        let [top, right, bottom, left] = self.desk_insets();
        Placement {
            x: left,
            y: top,
            w: (self.canvas.0 - left - right).max(0.0),
            h: (self.canvas.1 - top - bottom).max(0.0),
        }
    }

    /// Adjusts a resting tile when its widget enforces canonical geometry (`Widget::normalize_size`),
    /// keeping the box centered on its previous spot and clamped inside the desk area.
    fn normalize_tile(&self, id: &str, at: Placement, area: Placement) -> Placement {
        let Some((w, h)) = self.widgets.get(id).and_then(|slot| slot.widget.normalize_size((at.w, at.h), (area.w, area.h))) else {
            return at;
        };
        if (w - at.w).abs() < 0.5 && (h - at.h).abs() < 0.5 {
            return at;
        }
        let max_x = area.x + (area.w - w).max(0.0);
        let max_y = area.y + (area.h - h).max(0.0);
        Placement {
            x: (at.x + (at.w - w) / 2.0).round().clamp(area.x, max_x),
            y: (at.y + (at.h - h) / 2.0).round().clamp(area.y, max_y),
            w,
            h,
        }
    }

    /// Each card's place in the window: its draft while arranging, its record otherwise.
    pub(crate) fn card_tiles(&self, desk: &Desk) -> Vec<Placement> {
        let Some(layout) = &self.layout else { return Vec::new() };
        let area = self.desk_area();
        let placed = desk_cards::place(layout, &self.theme(), &desk.cards, area);
        let drafts = self.arrange.as_ref().map(|a| &a.drafts).or(self.left_drafts.as_ref().map(|(drafts, _)| drafts));
        desk.cards.iter().zip(placed).map(|(card, at)| {
            drafts.and_then(|d| d.get(&card.id)).copied().unwrap_or_else(|| self.normalize_tile(&card.id, at, area))
        }).collect()
    }

    /// Whether `id` is an ambient/flow widget rendered below regular cards without `card::view`.
    fn is_ambient(&self, id: &str) -> bool {
        self.widgets.get(id).is_some_and(|slot| slot.widget.is_ambient())
    }

    /// Resting geometry and capabilities of all non-ambient desk cards in `desk_area` coordinates.
    fn docks(&self, desk: &Desk, tiles: &[Placement]) -> Vec<Dock> {
        let area = self.desk_area();
        desk.cards
            .iter()
            .zip(tiles.iter())
            .filter(|(card, tile)| !self.is_ambient(&card.id) && tile.w > 0.0 && tile.h > 0.0)
            .map(|(card, tile)| Dock {
                id: card.id.clone(),
                rect: Placement { x: tile.x - area.x, y: tile.y - area.y, w: tile.w, h: tile.h },
                capabilities: self.widgets.get(&card.id).map_or_else(Vec::new, |slot| slot.widget.capabilities().to_vec()),
            })
            .collect()
    }

    /// A view for widget `id` at its current tile and surface box, as the shell would pass it.
    /// A widget's `virtual_rows` closures get `&Host` (Rune ties them to the window's state),
    /// so this is how a row builder recovers the theme, ink and tile it draws with.
    pub fn widget_view<'a>(&'a self, id: &'a str) -> Option<View<'a>> {
        // The stored theme outlives this call; the draft theme (while the menu edits it) does not,
        // so a row builder sees the stored one. Rows do not read the docks.
        let theme = self.layout.as_ref().map(|layout| &layout.theme)?;
        if self.is_overlay_only(id) {
            let frame = self.morphs.iter().find(|m| m.id == id)
                .map(|m| m.frame)
                .unwrap_or_else(|| Self::canvas_overlay_frame((self.canvas.0 * 0.85, self.canvas.1 * 0.85), self.canvas));
            let tint = theme.panel_surface_color();
            let ink = theme.panel_ink();
            let box_rect = Placement { x: 0.0, y: 0.0, w: frame.w, h: frame.h };
            return Some(self.view_of(id, theme, tint, ink, box_rect, box_rect, None, &[]));
        }
        let desk = self.desk()?;
        let card = desk.card(id)?;
        let index = desk.cards.iter().position(|c| c.id == id)?;
        let tile = *self.card_tiles(&desk).get(index)?;
        let frame = self.tile_and_frame(id).map(|(_, frame)| frame).unwrap_or(tile);
        let tint = card.tint(theme);
        let ink = theme.ink_on(tint);
        let frame_box = Placement { x: 0.0, y: 0.0, w: frame.w, h: frame.h };
        let tile_in_box = Placement { x: tile.x - frame.x, y: tile.y - frame.y, w: tile.w, h: tile.h };
        Some(self.view_of(id, theme, tint, ink, frame_box, tile_in_box, None, &[]))
    }

    /// A widget's local morph (`Act::open_popup` / `Act::open_transition`), while it exists.
    pub(crate) fn local_morph(&self, owner: &str, key: &str) -> Option<&crate::surface::LocalMorph> {
        self.local_morphs.iter().find(|m| m.owner == owner && m.key == key)
    }

    /// Drops every inner popup/transition of `owner` at once (its surface is closing or gone).
    pub(crate) fn clear_local_morphs(&mut self, owner: &str) {
        self.local_morphs.retain(|m| m.owner != owner);
    }

    /// Opens, reopens or retargets a widget-owned local morph.
    fn open_local_morph(&mut self, owner: &str, key: &str, target: Placement, origin: Placement, origin_radius: f32, target_radius: f32, kind: LocalMorphKind, tx: &mut Tx) {
        let finite = [target.x, target.y, target.w, target.h, origin.x, origin.y, origin.w, origin.h, origin_radius, target_radius]
            .into_iter().all(f32::is_finite);
        if !finite || target.w <= 0.0 || target.h <= 0.0 || origin.w <= 0.0 || origin.h <= 0.0 || !self.widgets.contains_key(owner) {
            return;
        }
        let now = Instant::now();
        let motion = if self.fixture_mode {
            crate::motion::Motion { scale: 0.0, ..self.motion }
        } else {
            self.motion
        };
        let target_radius = target_radius.max(0.0);
        let origin_radius = origin_radius.max(0.0);
        let view = kind != LocalMorphKind::Popup;
        let build = |motion: &crate::motion::Motion| match kind {
            LocalMorphKind::Popup => Morph::open_popup(key, motion, target, origin, origin_radius, target_radius, now),
            LocalMorphKind::View => Morph::open_view(key, motion, target, origin, origin_radius, target_radius, now),
            LocalMorphKind::Unfold => Morph::open_unfold(key, motion, target, origin, origin_radius, target_radius, now),
        };
        if let Some(existing) = self.local_morphs.iter_mut().find(|m| m.owner == owner && m.key == key) {
            let same_kind = existing.morph.fades() == !view && existing.morph.exact_origin() == (kind == LocalMorphKind::Unfold);
            if same_kind {
                let same_geom = existing.morph.frame == target && existing.morph.tile == origin
                    && (existing.morph.origin_radius - origin_radius.min(origin.w.min(origin.h) / 2.0).max(0.0)).abs() < 0.01
                    && (existing.morph.target_radius - target_radius.min(target.w.min(target.h) / 2.0).max(0.0)).abs() < 0.01;
                if same_geom {
                    let pose = existing.morph.pose(now);
                    if view && pose.open && pose.done {
                        existing.morph = build(&motion);
                        tx.instant();
                        crate::surface::keep_frames(tx);
                    } else if !existing.morph.is_open() {
                        existing.morph.reopen(now);
                        tx.instant();
                        crate::surface::keep_frames(tx);
                    }
                    return;
                }
                // A finished view transition starts over from the newly clicked origin;
                // one still running turns from its live clip (reversal). A popup whose
                // content grew after async data retargets from its current visible box.
                let pose = existing.morph.pose(now);
                if view && pose.open && pose.done {
                    existing.morph = build(&motion);
                } else {
                    existing.morph.retarget(&motion, target, origin, origin_radius, target_radius, now);
                    if !existing.morph.is_open() {
                        existing.morph.reopen(now);
                    }
                }
                tx.instant();
                crate::surface::keep_frames(tx);
                return;
            }
            // A popup replaced by a transition (or the reverse) starts fresh from the origin.
            existing.morph = build(&motion);
            tx.instant();
            crate::surface::keep_frames(tx);
            return;
        }
        let morph = build(&motion);
        self.local_morphs.push(crate::surface::LocalMorph { owner: owner.to_string(), key: key.to_string(), morph });
        tx.instant();
        crate::surface::keep_frames(tx);
    }

    fn close_local_morph(&mut self, owner: &str, key: &str, tx: &mut Tx) {
        let Some(local) = self.local_morphs.iter_mut().find(|m| m.owner == owner && m.key == key) else { return; };
        if !local.morph.is_open() { return; }
        local.morph.close(Instant::now());
        tx.instant();
        crate::surface::keep_frames(tx);
    }

    /// Read-only access to a mounted widget by `id`, for `virtual_rows` closures that need
    /// live fields (such as a `TextEdit` during inline rename) alongside [`Host::widget_view`].
    pub fn widget<W: Widget>(&self, id: &str) -> Option<&W> {
        let slot = self.widgets.get(id)?;
        let any: &dyn Any = slot.widget.as_ref();
        any.downcast_ref::<W>()
    }

    /// The view a widget draws with.
    fn view_of<'a>(&'a self, id: &'a str, theme: &'a Theme, tint: Color, ink: Color, frame: Placement, tile: Placement, pose: Option<Pose>, docks: &'a [Dock]) -> View<'a> {
        View {
            id,
            theme,
            theme_rev: self.theme_rev,
            motion: &self.motion,
            now: self.time,
            canvas: self.canvas,
            desk_area: self.desk_area(),
            docks,
            tint,
            ink,
            frame,
            tile,
            progress: pose.map_or(0.0, |p| p.progress),
            open: self.open.as_deref() == Some(id) || self.is_active_picker(id),
            arranging: self.arrange.is_some(),
            highlighted: self.menu.highlight.as_deref() == Some(id),
            host: self,
        }
    }

    /// The box a card opens into, or `None` when it does not open: a folder is 400 wide and
    /// as high as its body and 80 more, 500 at most; a widget says its own size.
    fn surface_frame(&self, desk: &Desk, card: &Card, tile: Placement, theme: &Theme) -> Option<Placement> {
        let tint = card.tint(theme);
        let ink = theme.ink_on(tint);
        let nested = desk_cards::nested_zone(self, desk, theme, ink, &card.id).map_or(0.0, |(_, h)| 10.0 + h);
        let (size, anchor) = if card.folder {
            ((OPEN_WIDTH, (desk_cards::folder_height(theme, &card.items) + nested + 80.0).min(OPEN_MAX)), None)
        } else {
            let slot = self.widgets.get(&card.id)?;
            let probe = Placement { x: 0.0, y: 0.0, w: OPEN_WIDTH, h: OPEN_MAX };
            let view = self.view_of(&card.id, theme, tint, ink, probe, Placement { x: 0.0, y: 0.0, w: tile.w, h: tile.h }, None, &[]);
            let anchor = slot.widget.surface_anchor();
            let size = match slot.widget.surface(&view)?.size {
                SurfaceSize::Box(w, h) => (w, h),
                // The module reports its own content; the nesting zone is added here, so a
                // card with nothing nested is exactly as tall as its content and one that
                // hosts a widget grows by that widget's compact height (as a folder grows
                // with its items). A header card's chrome is part of the module's number.
                SurfaceSize::Body(body) => (OPEN_WIDTH, (body + nested).min(OPEN_MAX)),
            };
            (size, anchor)
        };
        Some(match anchor {
            Some(anchor) => card::surface_box_sideways(tile, size, self.canvas, anchor),
            None => card::surface_box(tile, size, self.canvas),
        })
    }

    /// The size of the seamless grain tile in points: a whole multiple of 64 pt capped so the
    /// device-pixel tile stays within 512×512 (`IMAGE_ATLAS_SIZE`) instead of opening a standalone
    /// page.
    pub(crate) fn grain_size(&self) -> (f32, f32) {
        let max_pt = ((512.0 / self.scale.max(1.0)) / 64.0).floor().max(1.0) * 64.0;
        let side = 256.0f32.min(max_pt);
        (side, side)
    }

    /// The grain is made again only when its size or the theme's grain strength changes.
    pub(crate) fn refresh_grain(&mut self) {
        if self.layout.is_none() {
            return;
        }
        let strength = self.theme().glass_grain;
        if strength <= 0.0 {
            if self.grain_made_for.take().is_some() || self.grain.size() != (0, 0) {
                self.grain.set(0, 0, Vec::new());
            }
            return;
        }
        let (w, h) = self.grain_size();
        let size = ((w * self.scale).round().max(1.0) as u32, (h * self.scale).round().max(1.0) as u32);
        let made_for = (size.0, size.1, strength.to_bits());
        // Made again when the desk needs a larger one or the strength changed, never for a
        // smaller one, so a resize in arrange mode does not remake it on every move.
        let covers = self.grain_made_for.is_some_and(|(w, h, bits)| bits == made_for.2 && w >= size.0 && h >= size.1);
        if !covers {
            self.grain.set(size.0, size.1, crate::desk::grain_rgba(size.0, size.1, self.scale, strength));
            self.grain_made_for = Some(made_for);
        }
    }

    /// The backdrop of all themes: for optical glass themes (`uses_glass_shader`), builds the crisp
    /// half-resolution mip pyramid on a worker and releases the static CPU-blurred pixels; for
    /// non-shader themes, keeps the CPU-blurred wallpaper when `blur > 0.0` and releases both when
    /// unused (`r[shell.backdrop]`, `r[kernel.no-blocking-main-thread]`).
    pub(crate) fn refresh_backdrop(&mut self) {
        let theme = self.theme();
        let glass = theme.uses_glass_shader();
        // Release the crisp glass pyramid immediately when switching off a shader theme.
        if !glass {
            self.glass_wallpaper = None;
            self.glass_wallpaper_for = None;
        }
        // Release the static CPU-blurred wallpaper when `blur <= 0.0` OR when the GPU glass
        // shader owns the wallpaper pyramid (never keep two full-screen wallpaper copies in RAM).
        if glass || theme.blur <= 0.0 {
            if self.backdrop_for.take().is_some() || self.backdrop.size() != (0, 0) {
                self.backdrop.set(0, 0, Vec::new());
            }
        }
        if glass {
            if self.glass_wallpaper_making {
                return;
            }
            let source = crate::wallpaper::current();
            let (w, h) = crate::desktop_host::primary_size();
            let key = (source.clone(), (w, h));
            if self.glass_wallpaper_for.as_ref() == Some(&key) {
                return;
            }
            let Some(ui) = self.ui.get().cloned() else { return };
            self.glass_wallpaper_making = true;
            self.glass_wallpaper_gen = self.glass_wallpaper_gen.wrapping_add(1).max(1);
            let gen = self.glass_wallpaper_gen;
            let _ = std::thread::Builder::new().name("wallpaper-glass".into()).spawn(move || {
                let made = crate::wallpaper::make_glass(&source, (w.max(1) as u32, h.max(1) as u32), gen);
                ui.update(move |host: &mut Host, _tx: &mut Tx| {
                    host.glass_wallpaper_making = false;
                    if !host.theme().uses_glass_shader() {
                        host.glass_wallpaper = None;
                        host.glass_wallpaper_for = None;
                        return;
                    }
                    host.glass_wallpaper = made.map(Arc::new);
                    host.glass_wallpaper_for = Some(key);
                    host.refresh_backdrop();
                });
            });
            return;
        }
        if theme.blur <= 0.0 || self.backdrop_making {
            return;
        }
        let source = crate::wallpaper::current();
        let (w, h) = crate::desktop_host::primary_size();
        let key = (source.clone(), theme.blur.to_bits(), (w, h), self.scale.to_bits());
        if self.backdrop_for.as_ref() == Some(&key) {
            return;
        }
        let Some(ui) = self.ui.get().cloned() else { return };
        self.backdrop_making = true;
        let sigma = theme.blur * self.scale;
        let _ = std::thread::Builder::new().name("wallpaper-blur".into()).spawn(move || {
            let made = crate::wallpaper::make(&source, (w.max(1) as u32, h.max(1) as u32), sigma);
            ui.update(move |host: &mut Host, _tx: &mut Tx| {
                host.backdrop_making = false;
                let now_theme = host.theme();
                if now_theme.uses_glass_shader() || now_theme.blur <= 0.0 {
                    host.backdrop_for = None;
                    host.backdrop.set(0, 0, Vec::new());
                    return;
                }
                match made {
                    Some(image) => {
                        host.backdrop.set(image.width(), image.height(), image.into_raw());
                        host.backdrop_for = Some(key);
                    }
                    None => {
                        host.backdrop.set(0, 0, Vec::new());
                        host.backdrop_for = Some(key);
                    }
                }
                host.refresh_backdrop();
            });
        });
    }

    /// The tile and the box of a card on the desk.
    fn tile_and_frame(&self, id: &str) -> Option<(Placement, Placement)> {
        let desk = self.desk()?;
        let index = desk.cards.iter().position(|c| c.id == id)?;
        let tile = *self.card_tiles(&desk).get(index)?;
        let frame = self.surface_frame(&desk, &desk.cards[index], tile, &self.theme())?;
        Some((tile, frame))
    }

    /// The stationary tile, independent of whether its widget has a container surface.
    fn tile_for(&self, id: &str) -> Option<Placement> {
        let desk = self.desk()?;
        let index = desk.cards.iter().position(|card| card.id == id)?;
        self.card_tiles(&desk).get(index).copied()
    }

    /// A module popup is centered on its tile and clamped inside the desk canvas with a 10 pt
    /// margin so popups near a display edge or on smaller screens never clip off-screen (#483).
    fn overlay_frame(tile: Placement, size: (f32, f32), canvas: (f32, f32)) -> Placement {
        const MARGIN: f32 = 10.0;
        let max_w = (canvas.0 - 2.0 * MARGIN).max(160.0);
        let max_h = (canvas.1 - 2.0 * MARGIN).max(160.0);
        let w = size.0.min(max_w);
        let h = size.1.min(max_h);
        let x = (tile.x + (tile.w - w) / 2.0).clamp(MARGIN, (canvas.0 - MARGIN - w).max(MARGIN));
        let y = (tile.y + (tile.h - h) / 2.0).clamp(MARGIN, (canvas.1 - MARGIN - h).max(MARGIN));
        Placement { x, y, w, h }
    }

    /// A canvas-centered overlay frame for `overlay_only` modules (e.g. Explorer), clamped with
    /// standard desk margins.
    fn canvas_overlay_frame(size: (f32, f32), canvas: (f32, f32)) -> Placement {
        const MARGIN: f32 = 16.0;
        let max_w = (canvas.0 - 2.0 * MARGIN).max(320.0);
        let max_h = (canvas.1 - 2.0 * MARGIN).max(240.0);
        let w = size.0.min(max_w);
        let h = size.1.min(max_h);
        let x = ((canvas.0 - w) / 2.0).clamp(MARGIN, (canvas.0 - MARGIN - w).max(MARGIN));
        let y = ((canvas.1 - h) / 2.0).clamp(MARGIN, (canvas.1 - MARGIN - h).max(MARGIN));
        Placement { x, y, w, h }
    }

    fn valid_overlay_geometry(origin: Placement, radius: f32, size: (f32, f32)) -> bool {
        [origin.x, origin.y, origin.w, origin.h, radius, size.0, size.1].into_iter().all(f32::is_finite)
            && origin.w > 0.0 && origin.h > 0.0 && radius >= 0.0 && size.0 > 0.0 && size.1 > 0.0
    }

    fn open_overlay(&mut self, id: &str, origin: Placement, radius: f32, size: (f32, f32), tx: &mut Tx) {
        if self.arrange.is_some() || !Self::valid_overlay_geometry(origin, radius, size) || !self.widgets.contains_key(id) { return; }
        let Some(tile) = self.tile_for(id) else { return };
        let frame = Self::overlay_frame(tile, size, self.canvas);
        let origin = Placement { x: tile.x + origin.x, y: tile.y + origin.y, ..origin };
        self.open_overlay_with_frame(id, frame, origin, radius, tx);
    }

    fn open_canvas_overlay(&mut self, id: &str, size: (f32, f32), tx: &mut Tx) {
        if self.arrange.is_some() || !size.0.is_finite() || !size.1.is_finite() || size.0 <= 0.0 || size.1 <= 0.0 || !self.widgets.contains_key(id) {
            return;
        }
        let frame = Self::canvas_overlay_frame(size, self.canvas);
        // The clicked shortcut's rectangle when launched from the desk; otherwise a centered
        // origin so the canonical clip-morph expands cleanly from the middle.
        let (origin, radius) = if let Some((origin, radius)) = if id == "explorer" { self.pending_explorer_origin.take() } else { None } {
            (origin, radius)
        } else {
            let origin = Placement {
                x: frame.x + frame.w * 0.2,
                y: frame.y + frame.h * 0.2,
                w: (frame.w * 0.6).max(64.0),
                h: (frame.h * 0.6).max(64.0),
            };
            (origin, self.theme().radius_card)
        };
        self.open_overlay_with_frame(id, frame, origin, radius, tx);
    }

    fn is_active_picker(&self, id: &str) -> bool {
        self.file_pick.as_ref().is_some_and(|p| p.picker_widget == id)
    }

    fn is_top_picker_layer(&self, id: &str) -> bool {
        self.is_active_picker(id) || self.closing_picker.as_deref() == Some(id)
    }

    /// Starts an in-shell file/folder pick using any mounted widget implementing
    /// [`Widget::can_pick_files`], falling back to the kernel's OS dialog only when none is
    /// mounted (for example if the user disabled the explorer module).
    pub(crate) fn start_file_pick_request(
        &mut self,
        title: String,
        folder: bool,
        finish: HostPickFinish,
        tx: &mut Tx,
    ) {
        self.cancel_file_pick(tx);
        // A picker whose module is switched off must not take the request, even
        // while its widget is still mounted for a frame: the pick falls back to
        // the kernel's OS dialog instead.
        let disabled = self.menu.disabled_modules.shown();
        let picker_id = self
            .widgets
            .iter()
            .find(|(id, slot)| {
                slot.widget.can_pick_files() && !disabled.is_some_and(|d| d.contains(id.as_str()))
            })
            .map(|(id, _)| id.clone());
        let Some(picker_id) = picker_id else {
            self.call_long(
                "pick_shortcut_target",
                json!({ "folder": folder }),
                Duration::from_secs(300),
                Box::new(move |host: &mut Host, result, tx: &mut Tx| {
                    let mapped = result.map(|val| {
                        val.get("target")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    });
                    finish(host, mapped, tx);
                }),
            );
            return;
        };
        let id = self.next_pick_id;
        self.next_pick_id = self.next_pick_id.wrapping_add(1).max(1);
        self.file_pick = Some(ActiveFilePick {
            id,
            picker_widget: picker_id.clone(),
            finish,
        });
        let req = crate::widget::FilePickRequest {
            id,
            folder,
            title,
            initial_dir: None,
        };
        let mut accepted = false;
        self.with_dyn(&picker_id, tx, |widget, act| {
            accepted = widget.start_file_pick(req, act);
        });
        if !accepted {
            self.cancel_file_pick(tx);
        }
    }

    fn close_picker_morph(&mut self, picker_id: &str, tx: &mut Tx) {
        self.closing_picker = Some(picker_id.to_string());
        if let Some(morph) = self.morphs.iter_mut().find(|m| m.id == picker_id) {
            morph.close(Instant::now());
        }
        self.clear_local_morphs(picker_id);
        self.inspector.surface_epoch.fetch_add(1, Ordering::AcqRel);
        tx.instant();
        crate::surface::keep_frames(tx);
        self.update_visibility(tx);
    }

    pub(crate) fn complete_file_pick(&mut self, id: u64, chosen: Option<String>, tx: &mut Tx) {
        let Some(active) = self.file_pick.take() else { return };
        if active.id != id {
            self.file_pick = Some(active);
            return;
        }
        let picker_id = active.picker_widget;
        if self.open.as_deref() == Some(picker_id.as_str()) {
            self.open = None;
        }
        self.close_picker_morph(&picker_id, tx);
        (active.finish)(self, Ok(chosen), tx);
    }

    pub(crate) fn cancel_file_pick(&mut self, tx: &mut Tx) {
        let Some(active) = self.file_pick.take() else { return };
        let picker_id = active.picker_widget;
        let pick_id = active.id;
        self.with_dyn(&picker_id, tx, |widget, act| {
            widget.cancel_file_pick(pick_id, act);
        });
        if self.open.as_deref() == Some(picker_id.as_str()) {
            self.open = None;
        }
        self.close_picker_morph(&picker_id, tx);
        (active.finish)(self, Ok(None), tx);
    }

    fn open_overlay_with_frame(&mut self, id: &str, frame: Placement, origin: Placement, radius: f32, tx: &mut Tx) {
        let stacked_picker = self.is_active_picker(id);
        if !stacked_picker {
            self.cancel_file_pick(tx);
            desk_cards::close_folder_menu(self, tx);
            desk_cards::finish_rename(self, true);
        } else {
            self.closing_picker = None;
        }
        let now = Instant::now();
        if !stacked_picker {
            if let Some(other) = self.open.take() {
                if other != id {
                    if let Some(morph) = self.morphs.iter_mut().find(|m| m.id == other) { morph.close(now); }
                    self.clear_local_morphs(&other);
                }
            }
        }
        let theme = self.theme();
        let target_radius = theme.radius_surface;
        let morph = match self.morphs.iter().position(|m| m.id == id) {
            Some(index) if self.morphs[index].is_overlay() => {
                let mut morph = self.morphs.remove(index);
                morph.reopen_overlay(frame, origin, radius, &self.motion, now);
                morph
            }
            Some(index) => {
                self.morphs.remove(index);
                Morph::open_overlay(id, &self.motion, frame, origin, radius, target_radius, now)
            }
            None => Morph::open_overlay(id, &self.motion, frame, origin, radius, target_radius, now),
        };
        self.morphs.push(morph);
        if !stacked_picker {
            self.open = Some(id.to_string());
        }
        self.inspector.surface_epoch.fetch_add(1, Ordering::AcqRel);
        self.refresh_grain();
        tx.instant();
        crate::surface::keep_frames(tx);
        self.update_visibility(tx);
    }

    fn resize_overlay(&mut self, id: &str, size: (f32, f32), tx: &mut Tx) {
        if (self.open.as_deref() != Some(id) && !self.is_active_picker(id))
            || !size.0.is_finite()
            || !size.1.is_finite()
            || size.0 <= 0.0
            || size.1 <= 0.0
        {
            return;
        }
        let frame = if let Some(tile) = self.tile_for(id) {
            Self::overlay_frame(tile, size, self.canvas)
        } else if self.is_overlay_only(id) {
            Self::canvas_overlay_frame(size, self.canvas)
        } else {
            return;
        };
        if let Some(morph) = self.morphs.iter_mut().find(|m| m.id == id && m.is_overlay()) {
            morph.resize_overlay(frame, &self.motion, Instant::now());
            self.refresh_grain();
            tx.instant();
            crate::surface::keep_frames(tx);
        }
    }

    /// `toggleWidget`'s open: another open card folds first, then this one grows out of its
    /// tile (`r[motion.widget-integrity]`, `r[motion.clip-morph]`).
    pub(crate) fn open_card(&mut self, id: &str, tx: &mut Tx) {
        let Some((tile, frame)) = self.tile_and_frame(id) else { return };
        self.cancel_file_pick(tx);
        desk_cards::close_folder_menu(self, tx);
        desk_cards::finish_rename(self, true);
        let now = Instant::now();
        if let Some(other) = self.open.take() {
            if let Some(morph) = self.morphs.iter_mut().find(|m| m.id == other) {
                morph.close(now);
            }
            self.clear_local_morphs(&other);
        }
        let theme = self.theme();
        let strip = self.desk().and_then(|d| d.card(id).map(|c| c.strip)).unwrap_or(false);
        let morph = match self.morphs.iter().position(|m| m.id == id) {
            Some(index) if !self.morphs[index].is_overlay() => {
                // A close that is still running turns round from where it is.
                let mut morph = self.morphs.remove(index);
                morph.reopen(now);
                morph
            }
            Some(index) => {
                self.morphs.remove(index);
                Morph::open(id, &self.motion, frame, tile, card::tile_radius(&theme, strip), card::surface_radius(&theme), now)
            }
            None => Morph::open(id, &self.motion, frame, tile, card::tile_radius(&theme, strip), card::surface_radius(&theme), now),
        };
        self.morphs.push(morph);
        self.open = Some(id.to_string());
        self.inspector.surface_epoch.fetch_add(1, Ordering::AcqRel);
        tx.instant();
        crate::surface::keep_frames(tx);
        self.update_visibility(tx);
    }

    /// The close runs on `surfaceExit`, shorter when it interrupts the open.
    pub(crate) fn close_card(&mut self, tx: &mut Tx) {
        let Some(id) = self.open.take() else { return };
        self.cancel_file_pick(tx);
        self.inspector.surface_epoch.fetch_add(1, Ordering::AcqRel);
        desk_cards::close_folder_menu(self, tx);
        desk_cards::finish_rename(self, true);
        if let Some(morph) = self.morphs.iter_mut().find(|m| m.id == id) {
            morph.close(Instant::now());
        }
        self.clear_local_morphs(&id);
        tx.instant();
        crate::surface::keep_frames(tx);
        self.update_visibility(tx);
    }

    /// A press on a card's tile or on its open surface.
    pub(crate) fn toggle_card(&mut self, id: &str, tx: &mut Tx) {
        if self.arrange.is_some() {
            return;
        }
        if self.open.as_deref() == Some(id) {
            self.close_card(tx);
        } else {
            self.open_card(id, tx);
        }
    }

    /// Tells each widget whether it is on screen now: the open card's own widget, the ones
    /// nested in it, and any active modal file-picker overlay.
    fn update_visibility(&mut self, tx: &mut Tx) {
        let mut on = HashSet::new();
        if let Some(open) = &self.open {
            on.insert(open.clone());
            if let Some(desk) = self.desk() {
                for child in desk.nested.get(open).into_iter().flatten() {
                    on.insert(child.clone());
                }
            }
        }
        if let Some(pick) = &self.file_pick {
            on.insert(pick.picker_widget.clone());
        }
        let changed: Vec<(String, bool)> = self.widgets.iter().filter(|(id, slot)| slot.visible != on.contains(*id)).map(|(id, _)| (id.clone(), on.contains(id))).collect();
        for (id, visible) in changed {
            if let Some(slot) = self.widgets.get_mut(&id) {
                slot.visible = visible;
                slot.due = None;
            }
            self.with_dyn(&id, tx, |widget, act| widget.shown(visible, act));
        }
    }

    /// The widgets on screen as surfaces, active picker first, then the open one.
    fn visible_widgets(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.widgets.iter().filter(|(_, slot)| slot.visible).map(|(id, _)| id.clone()).collect();
        let picker = self.file_pick.as_ref().map(|p| p.picker_widget.as_str());
        let open = self.open.as_deref();
        ids.sort_by_key(|id| {
            if picker == Some(id.as_str()) {
                0u8
            } else if open == Some(id.as_str()) {
                1u8
            } else {
                2u8
            }
        });
        ids
    }

    /// Whether the host wants the desk's keys: a menu, the arrange island, a picker, or a surface is open.
    pub(crate) fn wants_keyboard(&self) -> bool {
        self.menu.open
            || self.arrange.is_some()
            || self.open.is_some()
            || self.file_pick.is_some()
            || self.rename.is_some()
            || self.folder_menu.is_some()
            || self.menu.theme_menu.as_ref().is_some_and(|m| m.morph.is_open())
            || self.menu.variant_menu.as_ref().is_some_and(|m| m.morph.is_open())
            || self.menu.theme_rename.is_some()
    }

    /// A press on the bare desk, outside the host: what is on top closes first — an active file
    /// picker overlay, the theme context menu/rename, the folder's menu, a rename, a widget's own
    /// popup, the sheet over the menu, then the open card (`setupDesktopOutsideClickHandler`).
    /// The menu panel itself is not a surface and stays.
    pub(crate) fn pointer_outside(&mut self, tx: &mut Tx) {
        if let Some(picker_id) = self.file_pick.as_ref().map(|p| p.picker_widget.clone()) {
            let mut closed = false;
            self.with_dyn(&picker_id, tx, |widget, act| closed = widget.outside(act));
            if !closed {
                self.cancel_file_pick(tx);
            }
            return;
        }
        if menu::close_variant_menu(self, tx) {
            return;
        }
        if menu::close_theme_menu(self, tx) {
            return;
        }
        if self.menu.theme_rename.is_some() {
            crate::menu_look::finish_rename(self, true, tx);
            return;
        }
        if self.arrange.as_ref().is_some_and(|a| a.add_popover) {
            close_add_popover(self);
            tx.instant();
            crate::surface::keep_frames(tx);
            return;
        }
        if self.folder_menu.is_some() {
            desk_cards::close_folder_menu(self, tx);
            return;
        }
        if self.rename.is_some() {
            desk_cards::finish_rename(self, true);
            return;
        }
        for id in self.visible_widgets() {
            let mut closed = false;
            self.with_dyn(&id, tx, |widget, act| closed = widget.outside(act));
            if closed {
                return;
            }
        }
        if self.menu.sheet.is_some() {
            menu::close_sheet(self, tx);
        } else {
            self.close_card(tx);
        }
    }

    /// Wheel travel over the desk at window point (`x`, `y`) (`wallpaper-wheel`): when an
    /// overlay popup is open and the pointer is inside it, the overlay receives raw deltas
    /// (preserving small touchpad travel); otherwise the card tile under the pointer receives
    /// whole notches. A wheel stamped with an older `surface_epoch` is dropped so a queued
    /// scroll never hits a newly opened or dismissed popup.
    pub(crate) fn wheel(&mut self, expected_epoch: u64, x: f32, y: f32, delta: f32, touchpad: bool, tx: &mut Tx) -> bool {
        if self.inspector.surface_epoch.load(Ordering::Acquire) != expected_epoch { return false; }
        if self.arrange.is_some() { return false; }
        if let Some(picker_id) = self.file_pick.as_ref().map(|p| p.picker_widget.clone()) {
            let Some(morph) = self.morphs.iter().find(|m| m.id == picker_id && m.is_overlay() && m.is_open()) else {
                return false;
            };
            let frame = morph.frame_at(Instant::now());
            if x < frame.x || y < frame.y || x >= frame.x + frame.w || y >= frame.y + frame.h {
                return false;
            }
            let mut changed = false;
            let redraw = self.with_dyn(&picker_id, tx, |widget, act| {
                changed = widget.overlay_wheel(x - frame.x, y - frame.y, delta, touchpad, act);
            });
            return changed || redraw;
        }
        if self.menu.open { return false; }
        if let Some(id) = self.open.clone() {
            let Some(morph) = self.morphs.iter().find(|m| m.id == id) else { return false };
            if morph.is_overlay() {
                if !morph.is_open() { return false; }
                let frame = morph.frame_at(Instant::now());
                if x < frame.x || y < frame.y || x >= frame.x + frame.w || y >= frame.y + frame.h { return false; }
                let mut changed = false;
                let redraw = self.with_dyn(&id, tx, |widget, act| changed = widget.overlay_wheel(x - frame.x, y - frame.y, delta, touchpad, act));
                return changed || redraw;
            }
            // A container surface: raw deltas to the widget, in the visible clip's points.
            let frame = morph.frame;
            let window = morph.pose(Instant::now()).clip.window(frame);
            let px = x - frame.x;
            let py = y - frame.y;
            if px < window.x || py < window.y || px >= window.x + window.w || py >= window.y + window.h { return false; }
            let mut changed = false;
            let redraw = self.with_dyn(&id, tx, |widget, act| changed = widget.surface_wheel(px, py, delta, touchpad, act));
            return changed || redraw;
        }
        let Some(desk) = self.desk() else { return false };
        let under = desk.cards.iter().zip(self.card_tiles(&desk))
            .filter(|(card, _)| !self.is_ambient(&card.id))
            .find(|(_, t)| x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h)
            .map(|(card, _)| card.id.clone())
            .or_else(|| {
                desk.cards.iter()
                    .find(|card| self.widgets.get(&card.id).is_some_and(|s| s.widget.is_ambient() && s.widget.ambient_wheel_contains(x, y)))
                    .map(|card| card.id.clone())
            });
        let Some(id) = under else { return false };
        let (notches, carry) = take_notches(self.wheel_carry.get(&id).copied().unwrap_or(0.0), delta);
        self.wheel_carry.insert(id.clone(), carry);
        if notches == 0 { return false; }
        let mut changed = false;
        let redraw = self.with_dyn(&id, tx, |widget, act| changed = widget.wheel(notches, touchpad, act));
        changed || redraw
    }

    /// `enterArrangeMode`: the open card folds, the island appears, every card the desk draws
    /// becomes a draft.
    pub(crate) fn start_arrange(&mut self, tx: &mut Tx) {
        if self.layout.is_none() {
            return;
        }
        self.cancel_file_pick(tx);
        self.close_card(tx);
        let desk = self.desk();
        let tiles = desk.as_ref().map(|d| self.card_tiles(d)).unwrap_or_default();
        let Some(layout) = &self.layout else { return };
        let drafts: BTreeMap<String, Placement> = desk.iter()
            .flat_map(|d| d.cards.iter())
            .zip(tiles)
            .filter(|(card, _)| !self.is_ambient(&card.id))
            .map(|(card, tile)| (card.id.clone(), tile))
            .collect();
        let side_right = layout.config["arrangeSide"].as_str() != Some("left");
        self.arrange = Some(Arrange::new(layout.rev, layout.config.clone(), drafts, side_right));
    }

    /// `leaveArrangeMode`: "Готово" pins every card still on the desk to its nearest corner
    /// and writes the drafts in one change from the session's revision; "Отменить" puts the
    /// layout back as the session found it and deletes the folders it created. The menu comes
    /// back.
    pub(crate) fn finish_arrange(&mut self, done: bool, tx: &mut Tx) {
        let Some(session) = self.arrange.take() else { return };
        self.left_drafts = Some((session.drafts.clone(), None));
        let side = json!({ "op": "arrange_side", "side": if session.side_right { "right" } else { "left" } });
        if done {
            let on_desk: HashSet<String> = self.desk().map(|d| d.cards.into_iter().map(|c| c.id).collect()).unwrap_or_default();
            let area = self.desk_area();
            let mut ops: Vec<Value> = session.drafts.iter().filter(|(id, _)| on_desk.contains(*id)).map(|(id, at)| {
                let local = Placement { x: at.x - area.x, y: at.y - area.y, ..*at };
                let mut op = arrange::pin(local, (area.w, area.h));
                op["op"] = json!("position");
                op["id"] = json!(id);
                op
            }).collect();
            for (id, slot) in &self.widgets {
                if on_desk.contains(id) {
                    if let Some(extra) = slot.widget.arrange_commit_ops(area) {
                        ops.extend(extra);
                    }
                }
            }
            ops.push(side);
            self.apply_from(ops, Some(session.base_rev), tx);
        } else {
            for slot in self.widgets.values_mut() {
                slot.widget.arrange_cancel();
            }
            let snapshot = &session.snapshot;
            let ops = vec![
                json!({ "op": "positions", "positions": snapshot.get("positions").cloned().unwrap_or(json!({})) }),
                json!({ "op": "structure", "hidden": snapshot.get("hidden").cloned().unwrap_or(json!([])), "instances": snapshot.get("instances").cloned().unwrap_or(json!([])), "nested": snapshot.get("nested").cloned().unwrap_or(json!({})) }),
                side,
            ];
            self.apply_from(ops, None, tx);
            for id in session.created_folders {
                self.call("delete_folder", json!({ "id": id }), Box::new(|_: &mut Host, _, _: &mut Tx| {}));
            }
        }
        self.settling_until = Some(Instant::now() + Duration::from_secs_f32(self.motion.duration(crate::motion::Token::Motion)));
        crate::surface::keep_frames(tx);
        if !self.menu.open {
            menu::toggle(self, tx);
        }
    }

    /// Arrange mode's one `desk_apply`. The drafts it leaves (`left_drafts`) go when the
    /// layout of the revision it answers with arrives, or at once when it fails.
    fn apply_from(&mut self, ops: Vec<Value>, base_rev: Option<u64>, _tx: &mut Tx) {
        let mut args = json!({ "ops": ops });
        if let Some(base) = base_rev {
            args["baseRev"] = json!(base);
        }
        self.call("desk_apply", args, Box::new(|state: &mut Host, result, tx: &mut Tx| {
            match result.map(|answer| answer["rev"].as_u64()) {
                Ok(Some(rev)) if state.layout.as_ref().is_none_or(|known| known.rev < rev) => {
                    if let Some((_, until)) = state.left_drafts.as_mut() {
                        *until = Some(rev);
                    }
                }
                Ok(_) => state.left_drafts = None,
                Err(error) => {
                    // The cards go back to their stored places, as the page re-renders them.
                    tx.instant();
                    state.left_drafts = None;
                    for slot in state.widgets.values_mut() {
                        slot.widget.arrange_cancel();
                    }
                    menu::error_toast(state, &format!("Не получилось: {error}"));
                }
            }
        }));
    }

    /// `createWidgetInstance`: a hidden base widget comes back instead; a singleton that is
    /// placed is refused; otherwise a new instance at `defaultWidgetPosition`.
    fn add_widget(&mut self, widget_type: &str, tx: &mut Tx) {
        let Some(layout) = &self.layout else { return };
        if layout.is_hidden(widget_type) {
            self.apply(vec![json!({ "op": "show", "id": widget_type })], tx);
            return;
        }
        let singleton = crate::catalog::desk_modules().any(|m| m.id == widget_type && m.meta["singleton"] == true);
        let placed = layout.config["instances"].as_array().is_some_and(|items| items.iter().any(|i| i["widgetType"] == widget_type))
            || layout.config["positions"].get(widget_type).is_some();
        if singleton && placed {
            return;
        }
        // The module's `instanceSize`, else `defaultWidgetPosition`'s 340 x 64.
        let size = crate::catalog::desk_modules().find(|m| m.id == widget_type).map(|m| m.meta["instanceSize"].clone()).unwrap_or_default();
        let (w, h) = (size["w"].as_f64().map_or(340.0, |w| w as f32), size["h"].as_f64().map_or(64.0, |h| h as f32));
        let id = format!("{widget_type}-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()));
        // `defaultWidgetPosition`, in the canvas's coordinates.
        let position = json!({ "x": (self.desk_area().w - w - 28.0).max(0.0), "y": 68.0, "w": w, "h": h });
        self.apply(vec![json!({ "op": "add_instance", "id": id, "type": widget_type, "position": position })], tx);
    }

    /// Runs `f` on widget `id` if it is a `W` and still on the desk, then what it asked for.
    pub(crate) fn with_widget<W: Widget>(&mut self, id: &str, tx: &mut Tx, f: impl FnOnce(&mut W, &mut Act<'_>)) {
        self.with_dyn(id, tx, |widget, act| {
            let any: &mut dyn Any = widget;
            if let Some(widget) = any.downcast_mut::<W>() {
                f(widget, act);
            }
        });
    }

    /// Runs `f` on widget `id` and applies what it asked for; true when it asked to be drawn
    /// again (`Act::redraw`).
    fn with_dyn(&mut self, id: &str, tx: &mut Tx, f: impl FnOnce(&mut dyn Widget, &mut Act<'_>)) -> bool {
        self.with_dyn_visibility(id, tx, None, f)
    }

    /// Only the regular tick gets a possible visibility capability. Event,
    /// reply, inspector, and fixture dispatch use the denied default.
    fn with_dyn_visibility(
        &mut self, id: &str, tx: &mut Tx, visibility: Option<(isize, Placement)>,
        f: impl FnOnce(&mut dyn Widget, &mut Act<'_>),
    ) -> bool {
        let Some(slot) = self.widgets.get_mut(id) else { return false };
        let gen = slot.gen;
        let mut act = Act::new(id, tx);
        act.visibility = visibility;
        f(slot.widget.as_mut(), &mut act);
        let ops = std::mem::take(&mut act.ops);
        drop(act);
        let redraw = ops.iter().any(|op| matches!(op, Op::Redraw));
        self.run_ops(id, gen, ops, tx);
        redraw
    }

    fn visibility_for_tick(&self, id: &str, now: Instant) -> Option<(isize, Placement)> {
        if !self.window_shown || self.probe_forced || self.redraw_probe.is_some()
            || self.menu.shown || self.menu.sheet_shown.is_some() || self.arrange.is_some()
            || self.open.as_deref() != Some(id)
            || !self.widgets.get(id).is_some_and(|slot| slot.visible)
        {
            return None;
        }
        let morph = self.morphs.iter().rev().next()?;
        let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
        if hwnd == 0 || morph.id != id || morph.is_overlay() {
            return None;
        }
        let pose = morph.pose(now);
        (pose.open && pose.done).then_some((hwnd, morph.frame))
    }

    /// A text field inside widget `id`, or the scratch field when it is gone.
    pub(crate) fn widget_field<W: Widget>(&mut self, id: &str, field: fn(&mut W) -> &mut TextEdit) -> &mut TextEdit {
        let found = self.widgets.get_mut(id).and_then(|slot| {
            let any: &mut dyn Any = slot.widget.as_mut();
            any.downcast_mut::<W>()
        });
        match found {
            Some(widget) => field(widget),
            None => &mut self.scratch,
        }
    }

    /// What a widget asked for in a handler, applied now that the handler is done.
    fn run_ops(&mut self, id: &str, gen: u64, ops: Vec<Op>, tx: &mut Tx) {
        for op in ops {
            match op {
                Op::Call { cmd, args, reply, timeout } => {
                    let owner = id.to_string();
                    match reply {
                        Some(reply) => self.call_within(&cmd, args, timeout, Box::new(move |host: &mut Host, result, tx: &mut Tx| host.reply(&owner, gen, reply, result, tx))),
                        None => {
                            let what = cmd.clone();
                            self.call_within(&cmd, args, timeout, Box::new(move |host: &mut Host, result, _tx: &mut Tx| {
                                if let Err(error) = result {
                                    log_frontend(host, &format!("{owner}: {what} failed: {error}"));
                                }
                            }))
                        }
                    }
                }
                Op::PickFile { title, folder, reply } => {
                    let owner = id.to_string();
                    self.start_file_pick_request(
                        title,
                        folder,
                        Box::new(move |host: &mut Host, result, tx: &mut Tx| {
                            host.reply_file_pick(&owner, gen, reply, result, tx);
                        }),
                        tx,
                    );
                }
                Op::CompleteFilePick { id: pick_id, chosen } => {
                    self.complete_file_pick(pick_id, chosen, tx);
                }
                Op::Save(fields) => {
                    let mut op = fields;
                    op["op"] = json!(if position_fields(&op) { "position" } else { "settings" });
                    op["id"] = json!(id);
                    self.apply(vec![op], tx);
                }
                Op::Toast { text, error } => {
                    self.toasts.show(text, error, None);
                    crate::surface::keep_frames(tx);
                }
                Op::Log(text) => log_frontend(self, &text),
                Op::Open => {
                    if self.open.as_deref() != Some(id) {
                        self.open_card(id, tx);
                    }
                }
                Op::OpenOverlay { origin, radius, size } => self.open_overlay(id, origin, radius, size, tx),
                Op::OpenCanvasOverlay { size } => self.open_canvas_overlay(id, size, tx),
                Op::OpenLocalMorph { key, target, origin, origin_radius, target_radius, kind } => {
                    self.open_local_morph(id, &key, target, origin, origin_radius, target_radius, kind, tx);
                }
                Op::CloseLocalMorph { key } => self.close_local_morph(id, &key, tx),
                Op::ResizeOverlay { size } => self.resize_overlay(id, size, tx),
                Op::Close => {
                    if self.is_active_picker(id) {
                        self.cancel_file_pick(tx);
                    } else if self.open.as_deref() == Some(id) {
                        self.close_card(tx);
                    }
                }
                Op::Hide => {
                    let instance = self.desk().and_then(|d| d.card(id).map(|c| c.instance)).unwrap_or(false);
                    let op = if instance { "remove_instance" } else { "hide" };
                    self.apply(vec![json!({ "op": op, "id": id })], tx);
                }
                Op::Redraw => {}
            }
        }
        if id == "explorer" {
            self.pending_explorer_origin = None;
        }
    }

    fn reply(&mut self, id: &str, gen: u64, reply: Reply, result: Result<Value, String>, tx: &mut Tx) {
        let Some(slot) = self.widgets.get_mut(id).filter(|slot| slot.gen == gen) else { return };
        let mut act = Act::new(id, tx);
        reply(slot.widget.as_mut(), result, &mut act);
        let ops = std::mem::take(&mut act.ops);
        drop(act);
        self.run_ops(id, gen, ops, tx);
    }

    fn reply_file_pick(
        &mut self,
        id: &str,
        gen: u64,
        reply: crate::widget::FilePickReply,
        result: Result<Option<String>, String>,
        tx: &mut Tx,
    ) {
        let Some(slot) = self.widgets.get_mut(id).filter(|slot| slot.gen == gen) else { return };
        let mut act = Act::new(id, tx);
        reply(slot.widget.as_mut(), result, &mut act);
        let ops = std::mem::take(&mut act.ops);
        drop(act);
        self.run_ops(id, gen, ops, tx);
    }

    /// A kernel event, to every widget whose type asked for it.
    /// Hands a kernel event to the widgets that listen for it. True when one asked to be
    /// drawn again: every other event leaves the frame as it is, because the host is one
    /// full-screen window and a redraw presents all of it (`r[shell.redraw-on-change]`).
    pub(crate) fn deliver_event(&mut self, event: &str, payload: &Value, snapshot: bool, tx: &mut Tx) -> bool {
        self.sticky.insert(event.to_string(), payload.clone());
        if event == "ota-state" {
            return crate::menu::accept_ota_state(self, payload, tx);
        }
        if matches!(event, "network-changed" | "vpn") {
            crate::desktop_host::refresh_online_async();
        }
        let ids: Vec<String> = self.widgets.iter().filter(|(_, slot)| slot.ty.events.contains(&event)).map(|(id, _)| id.clone()).collect();
        let mut redraw = false;
        for id in ids {
            redraw |= self.with_dyn(&id, tx, |widget, act| widget.on_event(event, payload, snapshot, act));
        }
        redraw
    }

    /// Notifies every mounted widget that the kernel WebSocket connected or reconnected.
    pub(crate) fn notify_connected(&mut self, tx: &mut Tx) {
        let ids: Vec<String> = self.widgets.keys().cloned().collect();
        for id in ids {
            self.with_dyn(&id, tx, |widget, act| widget.on_connected(act));
        }
    }

    /// Notifies widgets subscribed to `event` that the broker reported a sequence gap.
    pub(crate) fn notify_gap(&mut self, event: &str, tx: &mut Tx) {
        let ids: Vec<String> = self.widgets.iter()
            .filter(|(_, slot)| slot.ty.events.contains(&event))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.with_dyn(&id, tx, |widget, act| widget.on_gap(event, act));
        }
    }

    /// Updates logical canvas and DPI scale in place without resetting mounted widgets or their
    /// state (`r[desk.relayout-not-reset]`). Returns true when canvas or scale actually changed.
    pub(crate) fn apply_display_metrics(&mut self, physical_size: (i32, i32), scale: f32, tx: &mut Tx) -> bool {
        if physical_size.0 <= 0 || physical_size.1 <= 0 || !scale.is_finite() || scale <= 0.0 {
            return false;
        }
        let canvas = (physical_size.0 as f32 / scale, physical_size.1 as f32 / scale);
        let canvas_changed = (canvas.0 - self.canvas.0).abs() > 0.01
            || (canvas.1 - self.canvas.1).abs() > 0.01;
        let scale_changed = (scale - self.scale).abs() > 1e-4;
        if !canvas_changed && !scale_changed {
            return false;
        }
        self.canvas = canvas;
        self.scale = scale;
        if scale_changed {
            self.grain_made_for = None;
            self.svgs.borrow_mut().clear();
        }
        self.resync_open_surfaces();
        self.refresh_grain();
        self.refresh_backdrop();
        tx.instant();
        true
    }

    /// Realigns open or folding surfaces and the side menu to the updated canvas without dropping
    /// live widgets or their state (`r[desk.relayout-not-reset]`, `r[motion.widget-integrity]`).
    fn resync_open_surfaces(&mut self) {
        let updates: Vec<(usize, Placement, Placement)> = self
            .morphs
            .iter()
            .enumerate()
            .filter_map(|(idx, morph)| {
                if !morph.is_overlay() {
                    let (tile, frame) = self.tile_and_frame(&morph.id)?;
                    return Some((idx, frame, tile));
                }
                let size = (morph.frame.w, morph.frame.h);
                if let Some(tile) = self.tile_for(&morph.id) {
                    let frame = Self::overlay_frame(tile, size, self.canvas);
                    Some((idx, frame, tile))
                } else if self.is_overlay_only(&morph.id) {
                    let frame = Self::canvas_overlay_frame(size, self.canvas);
                    let origin = Placement {
                        x: frame.x + frame.w * 0.2,
                        y: frame.y + frame.h * 0.2,
                        w: (frame.w * 0.6).max(64.0),
                        h: (frame.h * 0.6).max(64.0),
                    };
                    Some((idx, frame, origin))
                } else {
                    None
                }
            })
            .collect();
        for (idx, frame, tile) in updates {
            if let Some(morph) = self.morphs.get_mut(idx) {
                morph.sync_frame(frame, tile);
            }
        }
        let insets = self.safe_insets();
        if let Some(panel) = self.menu.panel_morph.as_mut() {
            let (frame, opener) = crate::menu::panel_geometry_with_insets(self.canvas, insets);
            panel.sync_frame(frame, opener);
        }
        #[cfg(target_os = "android")]
        self.app_drawer
            .sync_geometry(self.canvas, self.safe_insets[0], self.safe_insets[2]);
    }

    /// Handles Android Home button press while already on the launcher: folds App Drawer,
    /// side menu, arrange mode, and any open card back to the clean desk (`r[motion.lifo-stack]`).
    #[cfg(target_os = "android")]
    pub(crate) fn handle_android_home(&mut self, tx: &mut Tx) -> bool {
        let mut changed = self.app_drawer.close_all(tx);
        if self.menu.open {
            menu::close(self, tx);
            changed = true;
        }
        if self.arrange.is_some() {
            self.finish_arrange(false, tx);
            changed = true;
        }
        if self.open.is_some() {
            self.close_card(tx);
            changed = true;
        }
        changed
    }

    /// Syncs the attached desktop child HWND, logical canvas, DPI scale, and Rune swapchain
    /// viewport to the current primary display (`r[desk.relayout-not-reset]`, `r[shell.window-region]`).
    pub(crate) fn sync_display_geometry(&mut self, tx: &mut Tx) -> bool {
        let hwnd = self.inspector.hwnd.load(Ordering::Acquire);
        if hwnd == 0 || !crate::desktop_host::window_is_attached(hwnd) {
            return false;
        }
        let ((phys_w, phys_h), bounds_changed) = match crate::desktop_host::sync_window_bounds(hwnd) {
            Ok(res) => res,
            Err(err) => {
                crate::desktop_host::note(&format!("display sync bounds skipped: {err}"));
                return false;
            }
        };
        let win_scale = crate::desktop_host::window_scale(hwnd) as f32;
        let scale = if win_scale.is_finite() && win_scale > 0.0 {
            win_scale
        } else {
            crate::desktop_host::primary_scale() as f32
        };
        let metrics_changed = self.apply_display_metrics((phys_w, phys_h), scale, tx);
        let render_mismatch = self
            .inspector
            .snapshot
            .lock()
            .ok()
            .is_some_and(|s| {
                (s.render_scale > 0.0 && (s.render_scale - scale).abs() > 1e-4)
                    || (s.render_viewport.0 > 0.0
                        && ((s.render_viewport.0 - self.canvas.0).abs() > 0.5
                            || (s.render_viewport.1 - self.canvas.1).abs() > 0.5))
            });
        if bounds_changed || metrics_changed || render_mismatch {
            crate::desktop_host::note(&format!(
                "display sync: phys={phys_w}x{phys_h} canvas={:.1}x{:.1} scale={:.3} (bounds={bounds_changed} metrics={metrics_changed} render_mismatch={render_mismatch})",
                self.canvas.0, self.canvas.1, self.scale
            ));
            if let Some(window) = self.inspector.window.lock().ok().and_then(|g| g.clone()) {
                window.sync_viewport();
                window.recheck_occlusion();
            }
            return true;
        }
        false
    }

    /// The window went off screen or came back (`App::on_visibility`). Off screen, no widget
    /// is woken for its timers and `audio-bands` is unsubscribed; back, the schedule runs at
    /// once so each catches up.
    pub(crate) fn set_window_shown(&mut self, shown: bool, tx: &mut Tx) {
        self.window_shown = shown;
        self.inspector.window_shown.store(shown, Ordering::Release);
        if let Ok(Some(outbox)) = self.inspector.outbox.lock().map(|g| g.clone()) {
            outbox.set_subscription("audio-bands", shown && !self.probe_forced);
        }
        if shown {
            self.sync_display_geometry(tx);
            tx.wake_at(tx.clock());
        } else if !self.probe_forced {
            // An unforced probe must never keep a covered desk awake. It is not resumed automatically.
            self.stop_redraw_probe();
            // Release transient tinted icon / SVG caches while the desk is covered off-screen.
            let mut mono = self.mono_icons.borrow_mut();
            if !mono.is_empty() {
                mono.clear();
                mono.shrink_to_fit();
            }
            drop(mono);
            let mut svgs = self.svgs.borrow_mut();
            if svgs.len() > 64 {
                svgs.clear();
                svgs.shrink_to_fit();
            }
        }
    }

    pub(crate) fn start_redraw_probe(&mut self, seconds: u64, forced: bool) -> Result<(), String> {
        if !forced && !self.window_shown { return Err("the desk is covered or hidden".into()); }
        if self.redraw_probe.is_some() { return Err("a redraw probe is already running".into()); }
        let probe = crate::redraw_probe::RedrawProbe::new(Instant::now(), seconds).map_err(str::to_string)?;
        self.inspector.probe_ticks.store(0, Ordering::Relaxed);
        self.redraw_probe = Some(probe);
        self.probe_forced = forced;
        self.inspector.probe_active.store(true, Ordering::Release);
        if forced {
            if let Ok(Some(outbox)) = self.inspector.outbox.lock().map(|g| g.clone()) {
                outbox.set_subscription("audio-bands", false);
            }
            if let Some(window) = self.inspector.window.lock().ok().and_then(|g| g.clone()) {
                window.set_ignore_cover(true);
            }
        }
        Ok(())
    }

    pub(crate) fn stop_redraw_probe(&mut self) -> bool {
        let stopped = self.redraw_probe.take().is_some();
        let was_forced = std::mem::take(&mut self.probe_forced);
        self.inspector.probe_active.store(false, Ordering::Release);
        if was_forced {
            if let Some(window) = self.inspector.window.lock().ok().and_then(|g| g.clone()) {
                window.set_ignore_cover(false);
                window.recheck_occlusion();
            }
            if let Ok(Some(outbox)) = self.inspector.outbox.lock().map(|g| g.clone()) {
                outbox.set_subscription("audio-bands", self.window_shown);
            }
        }
        stopped
    }

    /// A nested widget's compact form in its host's zone, `width` wide, in the host's ink.
    pub(crate) fn compact_of(&self, child: &str, host: &str, ink: Color, width: f32) -> Option<(El, f32)> {
        let slot = self.widgets.get(child)?;
        let theme = self.theme();
        let frame = Placement { x: 0.0, y: 0.0, w: width, h: 0.0 };
        let pose = self.morphs.iter().find(|m| m.id == host).map(|m| m.pose(Instant::now()));
        let view = self.view_of(child, &theme, ink, ink, frame, frame, pose, &[]);
        slot.widget.compact(&view)
    }
}

impl Host {
    /// [`MenuHost::call`] with its own deadline, for a command that runs for seconds
    /// (`r[ipc.long-commands-off-thread]`).
    fn call_within(&mut self, cmd: &str, args: Value, timeout: std::time::Duration, then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>) {
        let Some(ui) = self.ui.get().cloned() else {
            menu::error_toast(self, "Не получилось: нет связи с ядром");
            return;
        };
        let outbox = self.inspector.outbox.lock().ok().and_then(|slot| slot.clone());
        let Some(outbox) = outbox else {
            // The requester still hears it: a list stops saying "Загрузка…".
            ui.update(move |state: &mut Host, tx: &mut Tx| then(state, Err("нет связи с ядром".into()), tx));
            return;
        };
        // A timeout is written down, so a desk that lost its folders keeps a trace of the
        // call that failed.
        let logged = cmd != "frontend_log";
        let handler: crate::ws_client::ReplyHandler = Box::new(move |result| {
            ui.update(move |state: &mut Host, tx: &mut Tx| {
                if let Err(error) = &result {
                    if logged && error.starts_with("timeout:") {
                        log_frontend(state, error);
                    }
                }
                then(state, result, tx)
            });
        });
        // A refusal (the outbox is full) has already reached the handler.
        let _ = outbox.request_within(cmd, args, timeout, handler);
    }
}

#[cfg(feature = "test-fixtures")]
#[path = "widget_fixture.rs"]
mod widget_fixture;

/// The fields `desk_apply`'s `position` takes; anything else is a widget's setting.
fn position_fields(op: &Value) -> bool {
    op.as_object().is_some_and(|fields| fields.keys().all(|k| matches!(k.as_str(), "op" | "id" | "x" | "y" | "w" | "h" | "ax" | "ay" | "anchor" | "version")))
}

impl MenuHost for Host {
    fn menu(&mut self) -> &mut Menu {
        &mut self.menu
    }

    fn menu_ref(&self) -> &Menu {
        &self.menu
    }

    fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    fn toasts(&mut self) -> &mut Toasts<Self> {
        &mut self.toasts
    }

    fn theme_record(&self) -> Value {
        match (&self.draft, &self.layout) {
            (Some(draft), _) => crate::theme_record::normalize(draft),
            (None, Some(layout)) => crate::theme_record::normalize(&layout.config["theme"]),
            (None, None) => crate::theme_record::normalize(&Value::Null),
        }
    }

    fn preview_theme(&mut self, record: Value) {
        self.draft = Some(record);
        self.theme_rev = self.theme_rev.wrapping_add(1);
        self.motion = self.theme().motion();
        self.refresh_grain();
        self.refresh_backdrop();
    }

    fn apply(&mut self, ops: Vec<Value>, tx: &mut Tx) {
        self.apply_from(ops, None, tx);
    }

    fn call(&mut self, cmd: &str, args: Value, then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>) {
        self.call_within(cmd, args, crate::ws_client::REPLY_TIMEOUT, then);
    }

    fn call_long(&mut self, cmd: &str, args: Value, timeout: std::time::Duration, then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>) {
        self.call_within(cmd, args, timeout, then);
    }

    fn enter_arrange(&mut self, tx: &mut Tx) {
        self.start_arrange(tx);
    }

    fn grain(&self) -> (&Pixels, (f32, f32)) {
        (&self.grain, self.grain_size())
    }

    fn draws(&self, id: &str) -> bool {
        self.type_of(id).is_some()
    }

    fn settings_factory(&self, id: &str) -> Option<crate::settings::Factory> {
        self.type_of(id)?.settings
    }

    fn svg(&self, markup: &str, size: f32, colour: Color) -> Option<Pixels> {
        let images = self.images.as_ref()?;
        // The colour, opaque, replaces `currentColor`; its alpha is the drawing's opacity.
        let hex = colour.hex();
        let tinted = markup.replace("currentColor", &hex[..7]).replacen("<svg ", &format!("<svg opacity=\"{:.3}\" ", colour.a), 1);
        let key = (tinted.clone(), size.to_bits());
        let mut svgs = self.svgs.borrow_mut();
        // Every colour a theme preview passes through is a new entry: the cache is emptied
        // when it grows past what one desk draws, so dragging a slider cannot grow it forever.
        if svgs.len() >= 96 && !svgs.contains_key(&key) {
            svgs.clear();
            svgs.shrink_to_fit();
        }
        let image = svgs.entry(key).or_insert_with(|| images.svg(tinted.into_bytes(), size, self.scale));
        Some(image.pixels().clone())
    }

    fn shortcut_icon(&self, target: &str, icon: &str) -> Option<Pixels> {
        if target.is_empty() && icon.is_empty() {
            return None;
        }
        let key = icon_cache_key(target, icon);
        if let Some(cached) = self.icons.borrow().get(&key) {
            return cached.as_ref().map(|c| c.color.clone());
        }
        let mut icons = self.icons.borrow_mut();
        if icons.len() >= 128 && !icons.contains_key(&key) {
            icons.clear();
            icons.shrink_to_fit();
            let mut mono = self.mono_icons.borrow_mut();
            mono.clear();
            mono.shrink_to_fit();
        }
        icons.insert(key, None);
        self.wanted_icons
            .borrow_mut()
            .push((target.to_string(), icon.to_string()));
        None
    }

    fn pick_color(&mut self, initial: [u8; 3], then: Box<dyn FnOnce(&mut Self, [u8; 3], &mut Tx) + Send>) {
        let Some(ui) = self.ui.get().cloned() else { return };
        // The system dialog runs its own loop: on a worker, so the desk keeps drawing.
        let _ = std::thread::Builder::new().name("color-dialog".into()).spawn(move || {
            if let Some(rgb) = crate::desktop_host::choose_color(initial) {
                ui.update(move |state: &mut Host, tx: &mut Tx| then(state, rgb, tx));
            }
        });
    }

    fn pick_file(
        &mut self,
        title: &str,
        folder: bool,
        then: Box<dyn FnOnce(&mut Self, Result<Option<String>, String>, &mut Tx) + Send>,
        tx: &mut Tx,
    ) {
        self.start_file_pick_request(title.to_string(), folder, then, tx);
    }

    fn canvas(&self) -> (f32, f32) {
        self.canvas
    }

    fn safe_insets(&self) -> [f32; 4] {
        #[cfg(target_os = "android")]
        {
            self.safe_insets
        }
        #[cfg(not(target_os = "android"))]
        {
            [0.0; 4]
        }
    }

    fn desk_size(&self) -> (f32, f32) {
        let area = self.desk_area();
        (area.w, area.h)
    }

    fn arranging(&self) -> bool {
        self.arrange.is_some()
    }
}

/// A card's drag in arrange mode: it follows the pointer and snaps; over a card that hosts
/// others it marks the host (`nest-target`, or `nest-refused` with the reason on release), and
/// a release there nests it (`r[desk.nesting]`).
fn drag_card(state: &mut Host, id: &str, drag: &mut rune::el::Drag, tx: &mut Tx) {
    let area = state.desk_area();
    let host_under = |state: &Host, point: [f32; 2]| -> Option<String> {
        let session = state.arrange.as_ref()?;
        session.drafts.iter()
            .filter(|(other, at)| other.as_str() != id && point[0] >= at.x && point[0] <= at.x + at.w && point[1] >= at.y && point[1] <= at.y + at.h)
            .map(|(other, _)| other.clone())
            .next()
    };
    match drag.phase {
        rune::el::Phase::Down => {
            let Some(session) = state.arrange.as_mut() else { return };
            session.grab = session.drafts.get(id).copied();
            session.dragging = true;
            session.dragged = Some(id.to_string());
        }
        rune::el::Phase::Move => {
            let Some(session) = state.arrange.as_mut() else { return };
            let Some(start) = session.grab else { return };
            // `snapMove` works in the canvas's coordinates.
            let raw = (start.x + drag.dx - area.x, start.y + drag.dy - area.y);
            let others: BTreeMap<String, Placement> = session.drafts.iter().map(|(other, at)| (other.clone(), Placement { x: at.x - area.x, y: at.y - area.y, ..*at })).collect();
            let (x, y) = arrange::snap_move(id, raw, (start.w, start.h), (area.w, area.h), &others, arrange::alt_down());
            if let Some(draft) = session.drafts.get_mut(id) {
                draft.x = x + area.x;
                draft.y = y + area.y;
            }
            let host = host_under(state, drag.window_point());
            let desk = state.desk();
            state.nest_mark = host.map(|host| {
                let ok = desk.as_ref().is_some_and(|d| d.refusal(id, &host).is_none());
                (host, ok)
            });
        }
        rune::el::Phase::Up => {
            let host = if drag.cancelled() { None } else { host_under(state, drag.window_point()) };
            state.nest_mark = None;
            let Some(session) = state.arrange.as_mut() else { return };
            let start = session.grab.take();
            session.dragging = false;
            session.dragged = None;
            if drag.cancelled() {
                if let Some(start) = start {
                    session.drafts.insert(id.to_string(), start);
                }
                return;
            }
            let Some(host) = host else { return };
            match state.desk().map(|d| d.refusal(id, &host)) {
                Some(None) => {
                    // The draft stays where it was dropped until the layout nests the card, so
                    // it does not go back to its stored place first; a nested card is not drawn.
                    state.apply(vec![json!({ "op": "nest", "id": id, "host": host })], tx);
                }
                Some(Some(reason)) => {
                    // Refused: the card goes back where the drag began.
                    if let (Some(session), Some(start)) = (state.arrange.as_mut(), start) {
                        session.drafts.insert(id.to_string(), start);
                    }
                    menu::error_toast(state, &reason);
                }
                None => {}
            }
        }
    }
}

fn drag_handle(state: &mut Host, id: &str, edge: Edge, drag: &mut rune::el::Drag) {
    let area = state.desk_area();
    match drag.phase {
        rune::el::Phase::Down => {
            let Some(session) = state.arrange.as_mut() else { return };
            session.grab = session.drafts.get(id).copied();
            session.dragging = true;
        }
        rune::el::Phase::Move => {
            let Some(start) = state.arrange.as_ref().and_then(|s| s.grab) else { return };
            let symmetric = arrange::alt_down();
            let next = state.widgets.get(id)
                .and_then(|slot| slot.widget.resize(start, edge, (drag.dx, drag.dy), symmetric, (area.w, area.h)))
                .unwrap_or_else(|| arrange::resize(start, edge, (drag.dx, drag.dy), symmetric));
            if let Some(session) = state.arrange.as_mut() {
                session.drafts.insert(id.to_string(), next);
            }
            state.refresh_grain();
        }
        rune::el::Phase::Up => {
            let Some(session) = state.arrange.as_mut() else { return };
            session.grab = None;
            session.dragging = false;
        }
    }
}

/// One card, a module's widget or a folder, at its pose.
fn card_element(state: &Host, desk: &Desk, card: &Card, tile: Placement, theme: &Theme, look: &Look, now: Instant, grain_size: (f32, f32)) -> El {
    let arranging = state.arrange.is_some();
    // An independent popup leaves its card at the original tile with its original key.
    let morph = state.morphs.iter().find(|m| m.id == card.id && !m.is_overlay());
    let pose = morph.map(|m| m.pose(now));
    let frame = morph.map_or(tile, |m| m.frame);
    let tile_in_box = Placement { x: tile.x - frame.x, y: tile.y - frame.y, w: tile.w, h: tile.h };
    let tint = card.tint(theme);
    let ink = theme.ink_on(tint);
    let open = state.open.as_deref() == Some(card.id.as_str()) && morph.is_some();
    let opening = pose.is_some_and(|p| p.open && !p.done);

    // The nesting zone, shown while the card is a surface.
    let zone = pose.and_then(|_| desk_cards::nested_zone(state, desk, theme, ink, &card.id));
    let mut content = None;
    let mut nest = None;
    let mut tools = Vec::new();
    let mut tile_decor = None;
    if card.folder {
        if pose.is_some() {
            let mut body = col().w(BODY_W).child(desk_cards::folder_body(state, theme, card, ink, (frame.x + BODY_X, frame.y + BODY_Y)));
            if let Some((zone, _)) = zone {
                body = body.child(el().mt(10.0).child(zone));
            }
            content = Some(body_region(body, frame, opening.then(|| card.id.clone())));
        }
    } else if let Some(slot) = state.widgets.get(&card.id) {
        let view = state.view_of(&card.id, theme, tint, ink, frame, tile_in_box, pose, &[]);
        if card.bare {
            content = slot.widget.content(&view);
            tile_decor = slot.widget.tile_decor(&view);
            if let (Some(zone), Some(spec)) = (zone, slot.widget.surface(&view)) {
                if let Some(at) = spec.nest {
                    nest = Some((zone.0, at));
                }
            }
        } else if pose.is_some() {
            let mut body = col().w(BODY_W).children(slot.widget.content(&view));
            if let Some((zone, _)) = zone {
                body = body.child(el().mt(10.0).child(zone));
            }
            content = Some(body_region(body, frame, opening.then(|| card.id.clone())));
        }
        if arranging {
            tools = slot.widget.arrange_tools(&view);
        }
    }

    let mut overlay = Vec::new();
    if card.bare && opening {
        // A bare card has no header body to carry the reversal press, and the widget's own
        // background may swallow it; the shell lays the same `opening-body` over the box so a
        // press while it opens folds it back (`r[motion.reversal]`).
        let id = card.id.clone();
        overlay.push(el().key("opening-body").absolute(0.0, 0.0).size(frame.w, frame.h).on_press(card::toggle(&id)));
    }
    if let Some(decor) = tile_decor {
        overlay.push(decor);
    }
    if arranging {
        let (remove_id, instance) = (card.id.clone(), card.instance);
        overlay.push(arrange::remove_button(look, tile, format!("hit:remove:{}", card.id)).on_press(move |state: &mut Host, tx: &mut Tx| {
            // The draft goes when the layout drops the card (`sync_widgets`), not before, so the
            // card does not jump to its stored place on the way out.
            let op = if instance { "remove_instance" } else { "hide" };
            state.apply(vec![json!({ "op": op, "id": remove_id })], tx);
        }));
        for (edge, handle) in arrange::handles(look, tile, card.special()) {
            let id = card.id.clone();
            overlay.push(handle.key(format!("hit:resize:{}:{edge:?}", card.id)).on_drag(move |state: &mut Host, drag: &mut rune::el::Drag, _tx: &mut Tx| drag_handle(state, &id, edge, drag)));
        }
        overlay.extend(tools);
    }

    // `.nest-target` / `.nest-refused`: 2 px out; `.menu-highlight`: 4 px out.
    let outline = match &state.nest_mark {
        Some((host, ok)) if host == &card.id => Some((if *ok { theme.accent } else { theme.status_error }, 2.0)),
        _ => (state.menu.highlight.as_deref() == Some(card.id.as_str())).then_some((theme.accent, 4.0)),
    };
    let header = (!card.bare).then(|| Header { name: &card.name, desc: &card.desc, icon: &card.icon, ink, width: tile.w, expanded: open });
    let dragged = state.arrange.as_ref().is_some_and(|a| a.dragged.as_deref() == Some(card.id.as_str()));
    let id = card.id.clone();
    let head_id = card.id.clone();
    let folder_type = card.folder.then(|| card.widget_type.clone());
    let special = card.special();
    let bare = card.bare;
    card::view(state, card::Frame {
        id: &card.id,
        label: &card.name,
        theme,
        tint,
        strip: card.strip,
        radius_override: state.widgets.get(&card.id).and_then(|slot| slot.widget.card_radius(theme, tile)),
        clear: state.widgets.get(&card.id).and_then(|slot| slot.widget.clear_chrome()).unwrap_or(false),
        tile,
        frame,
        pose,
        grain: &state.grain,
        grain_size,
        header,
        content,
        nest,
        outline,
        overlay,
        dragged,
        editing: arranging,
        backdrop: (!theme.uses_glass_shader() && theme.blur > 0.0 && state.backdrop_for.is_some()).then_some((&state.backdrop, state.canvas)),
        // A module's card opens from anywhere on it, a folder from its header (`clickTarget`).
        // A morph can always be taken back: a press on a closing card opens it again from
        // where it is (`r[motion.reversal]`).
        // In arrange mode a card moves from its header, a bare card from anywhere on it
        // (`unidtk-core.js`: the header, or the clock's, player's, glyph bar's or Telegram's
        // own container), so a press inside a header card's body stays its own.
        window: Box::new(move |window: El| {
            if arranging {
                if !bare {
                    return window;
                }
                let id = id.clone();
                return window.on_drag(move |state: &mut Host, drag: &mut rune::el::Drag, tx: &mut Tx| drag_card(state, &id, drag, tx));
            }
            let mut window = window;
            if let Some(folder) = folder_type {
                // A folder takes files dropped from Explorer, open or not (`tauri://drag-drop`).
                window = window.on_drop_files(move |state: &mut Host, files: &[std::path::PathBuf], _tx: &mut Tx| {
                    let targets: Vec<String> = files.iter().map(|f| f.to_string_lossy().into_owned()).collect();
                    log_frontend(state, &format!("folder drop: {} path(s) on {folder}", targets.len()));
                    crate::menu_folders::describe_and_add(state, folder.clone(), targets);
                });
            }
            if special {
                window = window.on_press(card::toggle(&id));
            } else {
                // A press inside a card is the card's, never the desk's below it.
                window = window.on_press(|_: &mut Host| {});
            }
            window
        }),
        head: Box::new(move |head: El| {
            if arranging {
                return head.on_drag(move |state: &mut Host, drag: &mut rune::el::Drag, tx: &mut Tx| drag_card(state, &head_id, drag, tx));
            }
            if !special { head.on_press(card::toggle(&head_id)) } else { head }
        }),
    })
}

/// The optional popup is a second, keyed layer. Its owner continues drawing the tile below
/// it, including while this layer folds; the two never share a Rune element key. Returns the
/// clipped overlay surface and any unclipped floating popup (e.g. context menu) drawn above it.
fn overlay_element(state: &Host, card: &Card, tile: Placement, theme: &Theme, now: Instant, morph: &Morph) -> Option<(El, Option<El>)> {
    let slot = state.widgets.get(&card.id)?;
    let frame = morph.frame_at(now);
    let pose = morph.pose(now);
    let tile_in_box = Placement { x: tile.x - frame.x, y: tile.y - frame.y, w: tile.w, h: tile.h };
    let tint = card.tint(theme);
    let ink = theme.ink_on(tint);
    let view = state.view_of(&card.id, theme, tint, ink, frame, tile_in_box, Some(pose), &[]);
    let content = slot.widget.overlay(&view)?;
    let floating = if pose.open { slot.widget.overlay_popup(&view) } else { None };
    let window = pose.clip.window(frame);
    let mut body = el().absolute(0.0, 0.0).size(window.w, window.h).clip_rounded(pose.clip.radius)
        .child(el().absolute(-window.x, -window.y).size(frame.w, frame.h).child(content));
    if !pose.open {
        // The pixels survive the close, but its controls are no longer active.
        body = body.child(el().absolute(0.0, 0.0).size(window.w, window.h)
            .on_press(|_: &mut Host| {})
            .on_secondary_press(|_: &mut Host, _, _| {}));
    }
    let mut panel = el().key(format!("card:overlay:{}", card.id)).absolute(window.x, window.y).size(window.w, window.h)
        .radius(pose.clip.radius).shadow(16.0, 40.0, theme.scrim.alpha(0.6))
        .on_press(|_: &mut Host| {});
    // Keep the GPU glass layer outside `body`'s `clip_rounded` (`site.in_layer == false`) so
    // widget overlays refract live underlying UI across open, resting, and close morphs.
    if let Some(fx) = crate::surface_chrome::glass_effect_layer(
        theme,
        &crate::surface_chrome::SurfaceSpec::panel(theme.surface_wash(tint), pose.clip.radius),
    ) {
        panel = panel.child(fx.instant_changes().opacity(pose.opacity.clamp(0.0, 1.0)));
    }
    panel = panel.child(body);
    let surface = el().key(format!("widget:overlay:{}", card.id)).absolute(frame.x, frame.y).size(frame.w, frame.h)
        .child(panel);
    Some((surface, floating))
}

/// Renders an `overlay_only` module (no resting desk card) through the same clip-morph surface.
fn overlay_only_element(state: &Host, id: &str, theme: &Theme, now: Instant, morph: &Morph) -> Option<(El, Option<El>)> {
    let slot = state.widgets.get(id)?;
    let frame = morph.frame_at(now);
    let pose = morph.pose(now);
    let tile_in_box = Placement { x: 0.0, y: 0.0, w: frame.w, h: frame.h };
    let tint = theme.panel_surface_color();
    let ink = theme.panel_ink();
    let view = state.view_of(id, theme, tint, ink, frame, tile_in_box, Some(pose), &[]);
    let content = slot.widget.overlay(&view)?;
    let floating = if pose.open { slot.widget.overlay_popup(&view) } else { None };
    let window = pose.clip.window(frame);
    let mut body = el().absolute(0.0, 0.0).size(window.w, window.h).clip_rounded(pose.clip.radius)
        .child(el().absolute(-window.x, -window.y).size(frame.w, frame.h).child(content));
    if !pose.open {
        body = body.child(el().absolute(0.0, 0.0).size(window.w, window.h)
            .on_press(|_: &mut Host| {})
            .on_secondary_press(|_: &mut Host, _, _| {}));
    }
    let mut panel = el().key(format!("card:overlay:{id}")).absolute(window.x, window.y).size(window.w, window.h)
        .radius(pose.clip.radius).shadow(20.0, 48.0, theme.scrim.alpha(0.55))
        .on_press(|_: &mut Host| {});
    if let Some(fx) = crate::surface_chrome::glass_effect_layer(
        theme,
        &crate::surface_chrome::SurfaceSpec::panel(tint, pose.clip.radius),
    ) {
        panel = panel.child(fx.instant_changes().opacity(pose.opacity.clamp(0.0, 1.0)));
    }
    panel = panel.child(body);
    let surface = el().key(format!("widget:overlay:{id}")).absolute(frame.x, frame.y).size(frame.w, frame.h)
        .child(panel);
    Some((surface, floating))
}

/// Unclipped floating popups (`Widget::overlay_popup`) owned by an open container card or any
/// widget nested inside it (for example, the VPN server picker inside the Clock dashboard).
fn card_floating_popups(state: &Host, desk: &Desk, card: &Card, tile: Placement, theme: &Theme, now: Instant, morph: &Morph) -> Vec<El> {
    let pose = morph.pose(now);
    if !pose.open {
        return Vec::new();
    }
    let frame = morph.frame;
    let tile_in_box = Placement { x: tile.x - frame.x, y: tile.y - frame.y, w: tile.w, h: tile.h };
    let tint = card.tint(theme);
    let ink = theme.ink_on(tint);
    let mut out = Vec::new();
    if let Some(slot) = state.widgets.get(&card.id) {
        let view = state.view_of(&card.id, theme, tint, ink, frame, tile_in_box, Some(pose), &[]);
        if let Some(popup) = slot.widget.overlay_popup(&view) {
            out.push(popup);
        }
    }
    if let Some(children) = desk.nested.get(&card.id) {
        for child_id in children {
            if let Some(slot) = state.widgets.get(child_id) {
                let view = state.view_of(child_id, theme, tint, ink, frame, tile_in_box, Some(pose), &[]);
                if let Some(popup) = slot.widget.overlay_popup(&view) {
                    out.push(popup);
                }
            }
        }
    }
    out
}

/// The opened header card's body: under the header, `BODY_W` wide, scrolling. While the
/// card is still opening (`opening` names it), a press on the body does not reach what grows
/// in it: it folds the card back from where it is, so an open can always be taken back.
fn body_region(body: El, frame: Placement, opening: Option<String>) -> El {
    let region = col()
        .key("card-body-scroll")
        .absolute(BODY_X, BODY_Y)
        .w(BODY_W)
        .h((frame.h - BODY_Y - 17.0).max(0.0))
        .min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .child(body);
    let mut out = el().absolute(0.0, 0.0).size(frame.w, frame.h).child(region);
    if let Some(id) = opening {
        out = out.child(el().key("opening-body").absolute(BODY_X, BODY_Y).w(BODY_W).h((frame.h - BODY_Y).max(0.0)).on_press(card::toggle(&id)));
    }
    out
}

pub(crate) fn view(state: &Host, cx: &mut rune::runtime::Cx<Host>) -> El {
    let mut root = el().w_full().h_full();
    if !matches!(state.startup_data, StartupData::Released) || state.layout.is_none() {
        return root;
    }
    let theme = state.theme();
    // `.menu-container :focus-visible { outline: 2px solid var(--accent); outline-offset: 2px }`,
    // for every control the host draws, instead of Rune's 3 px system ring.
    cx.focus_ring(2.0, 2.0, theme.panel_accent_ink());
    let look = Look::panel(&theme);
    let arranging = state.arrange.is_some();
    // Every child of the desk is keyed: Rune knows an unkeyed one by its place, and a child
    // added in front (the grid) or a card moved to the top would shift the rest.
    //
    // Under everything, the bare desk inside the window region: a shadow's reach, the part of a
    // growing surface's box the clip has not reached yet. A press there is a press on the desk
    // (`pointer_outside`), as one outside the region is through the kernel; a surface takes
    // the presses inside itself.
    root = root.child(el().key("desk").absolute(0.0, 0.0).size(state.canvas.0, state.canvas.1)
        .on_press(|state: &mut Host, tx: &mut Tx| state.pointer_outside(tx)));
    if arranging {
        // `hit:` puts the dots inside the window region: the region clips painting, so an
        // unkeyed full-canvas layer is cut to whatever the cards and bars already cover and
        // the grid never shows. It takes the presses of the mode it belongs to, so a click on
        // the bare desk during arrange does not fall through to an icon.
        root = root.child(arrange::grid(&Look { fg: theme.fg, ..look.clone() }, state.desk_area())
            .key("hit:arrange-grid")
            .on_press(|_: &mut Host| {}));
    }

    // Widgets switched off (`config.hidden`) or nested are not drawn on the desk; their records
    // stay. The surfaces draw above the cards, the one opened last on top.
    let Some(desk_now) = state.desk() else { return root };
    let tiles = state.card_tiles(&desk_now);
    let docks = state.docks(&desk_now, &tiles);
    let area = state.desk_area();
    let now = Instant::now();
    let grain_size = state.grain_size();
    let mut ambient = Vec::new();
    let mut resting = Vec::new();
    let mut surfaces: Vec<(usize, El)> = Vec::new();
    let mut floating_popups: Vec<(usize, El)> = Vec::new();
    let mut picker_surfaces: Vec<(usize, El)> = Vec::new();
    let mut picker_popups: Vec<(usize, El)> = Vec::new();
    for (card, tile) in desk_now.cards.iter().zip(tiles) {
        if state.is_ambient(&card.id) {
            if let Some(slot) = state.widgets.get(&card.id) {
                let tint = card.tint(&theme);
                let ink = theme.ink_on(tint);
                let view = state.view_of(&card.id, &theme, tint, ink, area, tile, None, &docks);
                if let Some(element) = slot.widget.content(&view) {
                    ambient.push(element);
                }
            }
            continue;
        }
        let element = card_element(state, &desk_now, card, tile, &theme, &look, now, grain_size);
        match state.morphs.iter().position(|m| m.id == card.id) {
            Some(order) if state.morphs[order].is_overlay() => {
                resting.push(element);
                if let Some((popup, floating)) = overlay_element(state, card, tile, &theme, now, &state.morphs[order]) {
                    if state.is_top_picker_layer(&card.id) {
                        picker_surfaces.push((order, popup));
                        if let Some(floating) = floating {
                            picker_popups.push((order, floating));
                        }
                    } else {
                        surfaces.push((order, popup));
                        if let Some(floating) = floating {
                            floating_popups.push((order, floating));
                        }
                    }
                }
            }
            Some(order) => {
                surfaces.push((order, element));
                for floating in card_floating_popups(state, &desk_now, card, tile, &theme, now, &state.morphs[order]) {
                    floating_popups.push((order, floating));
                }
            }
            None => resting.push(element),
        }
    }
    for (order, morph) in state.morphs.iter().enumerate() {
        if morph.is_overlay() && state.is_overlay_only(&morph.id) {
            if let Some((popup, floating)) = overlay_only_element(state, &morph.id, &theme, now, morph) {
                if state.is_top_picker_layer(&morph.id) {
                    picker_surfaces.push((order, popup));
                    if let Some(floating) = floating {
                        picker_popups.push((order, floating));
                    }
                } else {
                    surfaces.push((order, popup));
                    if let Some(floating) = floating {
                        floating_popups.push((order, floating));
                    }
                }
            }
        }
    }
    surfaces.sort_by_key(|(order, _)| *order);
    floating_popups.sort_by_key(|(order, _)| *order);
    picker_surfaces.sort_by_key(|(order, _)| *order);
    picker_popups.sort_by_key(|(order, _)| *order);
    root = root.children(ambient)
        .children(resting)
        .children(surfaces.into_iter().map(|(_, element)| element))
        .children(floating_popups.into_iter().map(|(_, element)| element));
    if state.settling_until.is_some_and(|until| now < until) {
        // `body.arrange-settling`: for one motion step after arrange mode the desk takes no
        // press, so the second click of a double click on "Done" lands on nothing.
        root = root.child(el().key("hit:arrange-settling").absolute(0.0, 0.0).size(state.canvas.0, state.canvas.1).on_press(|_: &mut Host| {}));
    }
    if desk_now.cards.is_empty() && !arranging {
        // `#deskHint`: every widget is off the desk.
        root = root.child(
            // The key is on the text, not the full-canvas wrapper: only the words join the
            // window region (which clips painting), and the desktop around them stays
            // click-through.
            el().absolute(0.0, 0.0).w(state.canvas.0).h(state.canvas.1).items_center().justify_center()
                .child(text("Все виджеты скрыты — вернуть их можно в меню").key("hit:desk-hint").font(look.font(13.0, 400.0)).color(theme.fg.alpha(0.55))),
        );
    }

    if let Some(opener) = menu::opener(state, &theme, state.canvas) {
        root = root.child(opener);
    } else if arranging {
        // Inert at 40 % while arranging (`body.edit-mode .topbar-actions`).
        let lines = [([3.0, 12.0], [21.0, 12.0]), ([3.0, 6.0], [21.0, 6.0]), ([3.0, 18.0], [21.0, 18.0])];
        let (_, opener_rect) = menu::panel_geometry_with_insets(state.canvas, state.safe_insets());
        root = root.child(
            col().key("hit:menu-button-inert").absolute(opener_rect.x, opener_rect.y).size(opener_rect.w, opener_rect.h).radius(11.0).opacity(0.4)
                .fill(theme.bg_base.alpha(0.78)).border(1.0, theme.bg_elevated.alpha(0.08)).items_center().justify_center()
                .on_press(|_: &mut Host| {})
                .child(el().size(18.0, 18.0).shape(controls::glyph(&lines, theme.fg.alpha(0.45), 2.0))),
        );
    }
    if let Some(bar) = arrange_bar(state, &theme) {
        root = root.child(bar);
    }
    let canvas = state.canvas;
    #[cfg(target_os = "android")]
    if state.arrange.is_none() && state.open.is_none() && !state.menu.open {
        root = root.child(
            state
                .app_drawer
                .view_dock_pill(&theme, canvas, state.safe_insets[2]),
        );
    }
    if let Some(popover) = arrange_add_popover(state, &theme) {
        root = root.child(popover);
    }
    if let Some(panel) = menu::panel(state, &theme, canvas) {
        root = root.child(panel);
    }
    if let Some(popup) = menu::theme_context_menu(state, &theme, canvas) {
        root = root.child(popup);
    }
    if let Some(popup) = menu::variant_dropdown_menu(state, &theme, canvas) {
        root = root.child(popup);
    }
    if let Some(popup) = desk_cards::folder_menu(state, &theme, canvas) {
        root = root.child(popup);
    }
    #[cfg(target_os = "android")]
    {
        let backdrop_ref = (state.backdrop.size().0 > 0).then_some(&state.backdrop);
        if let Some(drawer) = state.app_drawer.view_overlay(&theme, canvas, backdrop_ref) {
            root = root.child(drawer);
        }
    }
    if !picker_surfaces.is_empty() {
        if state.file_pick.is_some() {
            // Modal scrim above the side menu and open card so outside clicks cancel the picker
            // without passing through to underlying controls (`r[motion.lifo-stack]`, `r[theme.tokens-only]`).
            root = root.child(
                el().key("hit:file-picker-backdrop")
                    .absolute(0.0, 0.0)
                    .size(canvas.0, canvas.1)
                    .fill(theme.scrim.alpha(0.26))
                    .on_press(|state: &mut Host, tx: &mut Tx| state.pointer_outside(tx)),
            );
        }
        root = root
            .children(picker_surfaces.into_iter().map(|(_, element)| element))
            .children(picker_popups.into_iter().map(|(_, element)| element));
    }
    root = root.child(crate::toast::view(&look, &theme, &state.toasts, canvas, |state: &mut Host, tx: &mut Tx| {
        if let Some(action) = state.toasts.take_action() {
            action(state, tx);
        }
    }));
    if let Some(probe) = &state.redraw_probe {
        // Inside the existing menu-button region, but no `hit:` key or input handler:
        // changing this opaque marker changes actual pixels without moving the hit region.
        let color = if probe.phase() { Color::WHITE } else { Color::BLACK };
        root = root.child(el().key("hit:redraw-probe").absolute(canvas.0 - 33.0, 21.0).size(4.0, 4.0).fill(color));
    }
    root
}

fn arrange_bar(state: &Host, theme: &Theme) -> Option<El> {
    let session = state.arrange.as_ref()?;
    let look = Look::panel(theme);
    let side_label = if session.side_right { "← На левый край" } else { "На правый край →" };
    let mut children = vec![
        arrange::hint(&look),
        controls::button(&look, "hit:arrange-side".into(), side_label, ButtonKind::Quiet, |state: &mut Host, _tx: &mut Tx| {
            if let Some(a) = state.arrange.as_mut() {
                a.side_right = !a.side_right;
            }
        }),
    ];
    if session.folder_form {
        let name = crate::controls::text_field(&session.folder_name, look.font(13.0, 400.0), look.fg).single_line().key("hit:arrange-folder-name")
            .placeholder("Название папки", look.fg.alpha(0.55))
            .on_edit(|state: &mut Host| match state.arrange.as_mut() {
                Some(a) => &mut a.folder_name,
                None => &mut state.scratch,
            })
            .on_submit(|state: &mut Host, _tx: &mut Tx| create_arrange_folder(state));
        let icons: Vec<El> = arrange::BAR_FOLDER_ICONS.iter().map(|(key, label)| {
            let key = *key;
            let on = session.folder_icon == key;
            col().key(format!("hit:arrange-icon:{key}")).label(*label).size(32.0, 32.0).radius(9.0).items_center().justify_center()
                .border(1.0, if on { look.accent_ink } else { look.elev.alpha(0.12) })
                .hover(look.elev.alpha(0.08))
                .child(svg_icon(state, crate::menu_desk::folder_icon(key), 18.0, look.fg.alpha(if on { 1.0 } else { 0.7 })))
                .on_press(move |state: &mut Host, _tx: &mut Tx| {
                    if let Some(a) = state.arrange.as_mut() {
                        a.folder_icon = key;
                    }
                })
        }).collect();
        // `.arrange-folder-name`: 32 px, 4 x 10, a 16 % border on 20 % scrim, radius 9.
        children.push(
            col().gap(8.0)
                .child(el().w_full().min_h(32.0).px(10.0).py(4.0).radius(9.0).border(1.0, look.elev.alpha(0.16)).border_layout().fill(look.scrim.alpha(0.2)).items_center().child(name))
                .child(arrange::row_of(icons))
                .child(controls::button(&look, "hit:arrange-folder-create".into(), "Создать", ButtonKind::Normal, |state: &mut Host, _tx: &mut Tx| create_arrange_folder(state))),
        );
    }
    children.push(controls::button(&look, "hit:arrange-folder".into(), "+ Папка", ButtonKind::Normal, |state: &mut Host, _tx: &mut Tx| {
        if let Some(a) = state.arrange.as_mut() {
            a.folder_form = !a.folder_form;
        }
    }));
    let add_button = controls::button(&look, "hit:arrange-add".into(), "+ Виджет", ButtonKind::Normal, |state: &mut Host, tx: &mut Tx| {
        toggle_add_popover(state, tx);
    }).drawn_rect_into(&state.arrange_add_rect);
    children.push(col().child(add_button));
    children.push(controls::button(&look, "hit:arrange-cancel".into(), "Отменить", ButtonKind::Normal, |state: &mut Host, tx: &mut Tx| state.finish_arrange(false, tx)));
    children.push(controls::button(&look, "hit:arrange-done".into(), "Готово", ButtonKind::Primary, |state: &mut Host, tx: &mut Tx| state.finish_arrange(true, tx)));
    Some(arrange::bar_frame(&look, theme, state.canvas, session.side_right, session.dragging, children, &state.arrange_bar_rect))
}

/// Where the "+ Виджет" popover lands: beside the island, on the side facing the desk,
/// 250 px wide, centred on the island and 11 px off its border, at most 420 px tall and
/// 144 px short of the window (`.widget-add-popover`).
fn add_popover_frame(canvas: (f32, f32), bar: [f32; 4], side_right: bool) -> Placement {
    let count = crate::catalog::desk_modules().count() as f32;
    let natural_h = 16.0 + count * 48.0 + (count - 1.0).max(0.0) * 4.0;
    let max_h = 420.0f32.min(canvas.1 - 144.0).max(120.0);
    let h = natural_h.min(max_h);
    let w = 250.0;
    let bar = if bar[2] > 1.0 && bar[3] > 1.0 {
        bar
    } else {
        let x = if side_right { canvas.0 - 12.0 - 188.0 } else { 12.0 };
        [x, canvas.1 / 2.0 - 133.0, 188.0, 240.0]
    };
    let x = if side_right { bar[0] - 11.0 - w } else { bar[0] + bar[2] + 11.0 };
    let x = x.clamp(12.0, (canvas.0 - w - 12.0).max(12.0));
    let y = (bar[1] + (bar[3] - h) / 2.0).clamp(12.0, (canvas.1 - h - 12.0).max(12.0));
    Placement { x, y, w, h }
}

fn toggle_add_popover(state: &mut Host, tx: &mut Tx) {
    let now = Instant::now();
    let origin = {
        let r = state.arrange_add_rect.get();
        if r[2] > 1.0 && r[3] > 1.0 {
            Placement { x: r[0], y: r[1], w: r[2], h: r[3] }
        } else {
            Placement { x: 0.0, y: 0.0, w: 1.0, h: 1.0 }
        }
    };
    let canvas = state.canvas;
    let motion = state.motion;
    let bar = state.arrange_bar_rect.get();
    let Some(session) = state.arrange.as_mut() else { return; };
    let was_open = session.add_popover;
    if was_open {
        session.add_popover = false;
        if let Some(morph) = session.popover_morph.as_mut() {
            morph.close(now);
        } else {
            session.popover_morph = None;
        }
    } else {
        let frame = add_popover_frame(canvas, bar, session.side_right);
        let origin = crate::surface::project_origin(origin, frame);
        let morph = match session.popover_morph.take() {
            Some(mut morph) => {
                // Same popover folding back turns round from where it is.
                morph.retarget(&motion, frame, origin, 9.0, 12.0, now);
                if !morph.is_open() { morph.reopen(now); }
                morph
            }
            None => Morph::open_popup("arrange-add-popover", &motion, frame, origin, 9.0, 12.0, now),
        };
        session.add_popover = true;
        session.popover_morph = Some(morph);
    }
    tx.instant();
    crate::surface::keep_frames(tx);
}

/// The "+ Виджет" popover drawn through its canonical morph, or while it folds back.
fn arrange_add_popover(state: &Host, theme: &Theme) -> Option<El> {
    let session = state.arrange.as_ref()?;
    let morph = session.popover_morph.as_ref()?;
    if !session.add_popover && morph.pose(Instant::now()).done { return None; }
    let look = Look::panel(theme);
    let frame = morph.frame;
    let pose = morph.pose(Instant::now());
    let layout = state.layout.as_ref();
    let mut list = col().gap(4.0);
    for module in crate::catalog::desk_modules() {
        let singleton = module.meta["singleton"] == true;
        let placed = layout.is_some_and(|l| !l.is_hidden(&module.id) && (l.config["positions"].get(&module.id).is_some() || l.config["instances"].as_array().is_some_and(|i| i.iter().any(|x| x["widgetType"] == module.id.as_str()))));
        let disabled = singleton && placed;
        let id = module.id.clone();
        let mut option = row_el(format!("hit:add:{id}"))
            .hover(look.elev.alpha(0.07))
            .opacity(if disabled { 0.5 } else { 1.0 })
            .child(col().size(30.0, 30.0).radius(8.0).fill(look.elev.alpha(0.06)).items_center().justify_center().child(svg_icon(state, &module.icon, 18.0, look.fg.alpha(0.8))))
            .child(
                col().grow(1.0).min_w(0.0).gap(1.0)
                    .child(text(module.meta["name"].as_str().unwrap_or(&module.id).to_string()).font(look.font(11.52, 400.0)).color(look.fg.alpha(0.88)).single_line().truncate())
                    .child(text(module.meta["description"].as_str().unwrap_or(&module.id).to_string()).font(look.font(11.0, 400.0)).color(look.fg.alpha(0.65)).single_line().truncate()),
            );
        if !disabled {
            option = option.on_press(move |state: &mut Host, tx: &mut Tx| {
                close_add_popover(state);
                crate::surface::keep_frames(tx);
                state.add_widget(&id, tx);
            });
        }
        list = list.child(option);
    }
    let mut content = col().w(frame.w).h(frame.h).padding(8.0).radius(12.0);
    if !theme.uses_glass_shader() {
        content = content.fill(look.surface.alpha(theme.surface_opacity));
    }
    let content = content
        .border(1.0, look.elev.alpha(theme.border_opacity.max(0.12))).border_layout()
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .child(list);
    let spec = crate::surface_chrome::SurfaceSpec::popup(theme.panel_surface_color(), 12.0);
    Some(crate::surface::clip_el_surface("hit:add-popover", frame, pose, theme, &spec, content).on_press(|_: &mut Host| {}))
}

fn close_add_popover(state: &mut Host) {
    let now = Instant::now();
    if let Some(session) = state.arrange.as_mut() {
        session.add_popover = false;
        if let Some(morph) = session.popover_morph.as_mut() { morph.close(now); }
    }
}

fn row_el(key: String) -> El {
    rune::el::row().key(key).w_full().min_h(48.0).px(8.0).py(7.0).gap(10.0).radius(8.0).items_center()
}

fn create_arrange_folder(state: &mut Host) {
    let Some(session) = state.arrange.as_mut() else { return };
    let name = session.folder_name.text.trim().to_string();
    let name = if name.is_empty() { "Новая папка".to_string() } else { name };
    let icon = crate::menu_desk::folder_icon(session.folder_icon);
    let id = format!("folder_{}", uuid_like());
    session.created_folders.push(id.clone());
    session.folder_form = false;
    session.folder_name = TextEdit::new("").with_input_budget(rune::InputBudget::chars(40).user_input_only());
    state.call("save_folder", json!({ "folder": { "id": id, "name": name, "icon_svg": icon, "items": [] } }), Box::new(|state: &mut Host, result, _tx: &mut Tx| {
        if let Err(error) = result {
            menu::error_toast(state, &format!("Не получилось: {error}"));
        }
    }));
}

fn uuid_like() -> String {
    let n = crate::theme_record::new_color_seed();
    let m = crate::theme_record::new_color_seed();
    format!("{n:08x}-{:04x}-4{:03x}-{:04x}-{m:08x}{:04x}", n >> 16, m & 0xfff, (n & 0x3fff) | 0x8000, m >> 16)
}

/// Escape, in the page's order: the folder's menu and a rename, a widget's own popup, the
/// sheet over the menu, the menu (VPN steps back first), arrange mode, then the open card
/// (`collapseAllShellWidgets`). Ctrl+V pastes copied files or a link into the open folder.
pub(crate) fn on_key(state: &mut Host, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if let Some(picker_id) = state.file_pick.as_ref().map(|p| p.picker_widget.clone()) {
        if event.key == rune::Key::Escape {
            let mut closed = false;
            state.with_dyn(&picker_id, tx, |widget, act| closed = widget.escape(act));
            if !closed {
                state.cancel_file_pick(tx);
            }
            return true;
        }
        let mut handled = false;
        state.with_dyn(&picker_id, tx, |widget, act| handled = widget.key(event, act));
        return handled;
    }
    if event.is_command('v') && !event.mods.shift && !event.mods.alt && state.rename.is_none() && !state.menu.open {
        let folder = state.open.as_ref().and_then(|open| state.desk()?.card(open).filter(|c| c.folder).map(|c| c.widget_type.clone()));
        if let Some(folder) = folder {
            crate::menu_folders::paste(state, &folder);
            return true;
        }
    }
    if event.key != rune::Key::Escape {
        if !state.menu.open && state.rename.is_none() && state.arrange.is_none() {
            if let Some(id) = state.open.clone() {
                let mut handled = false;
                state.with_dyn(&id, tx, |widget, act| handled = widget.key(event, act));
                if handled {
                    return true;
                }
            }
        }
        return false;
    }
    #[cfg(target_os = "android")]
    if state.app_drawer.is_open() {
        let motion = state.motion;
        if state.app_drawer.close(&motion, tx) {
            return true;
        }
    }
    if state.folder_menu.is_some() {
        desk_cards::close_folder_menu(state, tx);
        return true;
    }
    if state.rename.is_some() {
        desk_cards::finish_rename(state, false);
        return true;
    }
    if state.menu.open && menu::escape(state, tx) {
        return true;
    }
    for id in state.visible_widgets() {
        let mut closed = false;
        state.with_dyn(&id, tx, |widget, act| closed = widget.escape(act));
        if closed {
            return true;
        }
    }
    if menu::escape(state, tx) {
        return true;
    }
    if state.arrange.as_ref().is_some_and(|a| a.add_popover || a.popover_morph.as_ref().is_some_and(|m| !m.pose(Instant::now()).done)) {
        close_add_popover(state);
        tx.instant();
        crate::surface::keep_frames(tx);
        return true;
    }
    if state.arrange.is_some() {
        state.finish_arrange(false, tx);
        return true;
    }
    if state.open.is_some() {
        state.close_card(tx);
        return true;
    }
    false
}

/// Ends an expired toast and re-arms its wake while the desk cannot draw yet: a toast shown
/// before the startup snapshot arrives or before the first layout must still leave on time,
/// not hang until something else wakes the frame.
fn toast_wait(state: &mut Host, tx: &mut Tx) -> bool {
    let now = Instant::now();
    let had_toast = state.toasts.current.is_some();
    if let Some(until) = state.toasts.expire(now) {
        tx.wake_at(tx.clock() + until.saturating_duration_since(now).as_secs_f64());
    }
    had_toast && state.toasts.current.is_none()
}

/// Runs at the start of every frame: the widgets' wakes, the morphs (a frame each while one
/// runs, then none), the toast's end, the menu's slide-out and the arrange settle. An idle
/// desk wakes only when a widget asks (the clock once a second or once a minute).
pub(crate) fn poll(state: &mut Host, _: f64, tx: &mut Tx) -> bool {
    if matches!(state.startup_data, StartupData::AwaitingReady { .. }) { return toast_wait(state, tx); }
    if let StartupData::Waiting(deadline) = state.startup_data {
        let complete = state.layout.is_some()
            && state.menu.disabled_modules.ready().is_some()
            && state.menu.folders.ready().is_some();
        if !complete {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                tx.wake_after(remaining);
                return false;
            }
            crate::desktop_host::note("startup snapshot timed out; using available desk data");
            if state.layout.is_none() {
                state.layout = Some(Layout::empty());
                state.refresh_grain();
                state.refresh_backdrop();
            }
        }
        state.startup_data = StartupData::Released;
        tx.instant();
    }
    if !state.show_requested {
        let hwnd = state.inspector.hwnd.load(Ordering::Acquire);
        if crate::desktop_host::window_is_attached(hwnd) {
            if let Some(ui) = state.ui.get() {
                state.show_requested = true;
                ui.show();
                crate::desktop_host::note("desktop reveal requested after attachment and startup data");
            }
        }
    }
    let Some(layout) = &state.layout else { return toast_wait(state, tx) };
    let mut changed = false;
    // The widgets follow the desk: made, synced or dropped when the layout or the
    // switched-off modules change.
    let disabled: Vec<String> = state.menu.disabled_modules.shown().map(|set| {
        let mut list: Vec<String> = set.iter().cloned().collect();
        list.sort();
        list
    }).unwrap_or_default();
    let signature = (layout.instance.clone(), layout.rev, disabled);
    if state.synced.as_ref() != Some(&signature) {
        state.synced = Some(signature);
        let made = state.sync_widgets();
        state.replay_events(&made, tx);
        if state.inspector.outbox.lock().ok().and_then(|g| g.as_ref().map(|_| ())).is_some() {
            for id in &made {
                state.with_dyn(id, tx, |widget, act| widget.on_connected(act));
            }
        }
        state.update_visibility(tx);
        changed = true;
    }

    state.time = LocalTime::now();
    let instant = Instant::now();
    let mut next = f64::INFINITY;
    let at = |instant: Instant, until: Instant, tx: &Tx| tx.clock() + until.saturating_duration_since(instant).as_secs_f64();

    // r[shell.wake-schedule]: this is a finite diagnostic, disabled unless requested through
    // the authenticated inspector. An unforced probe cancels when hidden; a `--force` probe
    // runs bounded behind covering windows and restores occlusion immediately on expiry.
    if state.window_shown || state.probe_forced {
        if let Some(probe) = &mut state.redraw_probe {
            match probe.advance(instant) {
                Some(tick) => {
                    if tick {
                        state.inspector.probe_ticks.fetch_add(1, Ordering::Relaxed);
                        tx.instant();
                        changed = true;
                    }
                    next = next.min(at(instant, probe.due(), tx));
                }
                None => {
                    changed |= state.stop_redraw_probe();
                }
            }
        }
    }

    // Each widget's wake: a tick when it is due, then its next wake, the earliest kept. Off
    // screen nothing is woken: a clock nobody sees does not tick the desk.
    let ids: Vec<String> = if state.window_shown { state.widgets.keys().cloned().collect() } else { Vec::new() };
    for id in ids {
        let due = state.widgets.get(&id).and_then(|slot| slot.due);
        if due.is_some_and(|due| instant >= due) {
            let time = state.time;
            let mut redraw = false;
            let visibility = state.visibility_for_tick(&id, instant);
            state.with_dyn_visibility(&id, tx, visibility, |widget, act| redraw = widget.tick(&time, act));
            changed |= redraw;
            if let Some(slot) = state.widgets.get_mut(&id) {
                slot.due = None;
            }
        }
        if let Some(slot) = state.widgets.get_mut(&id) {
            // Never sooner than a frame: a widget that asks for "now" does not spin the desk.
            let wanted = slot.widget.wake(&state.time).map(|seconds| instant + Duration::from_secs_f64(seconds.max(0.004)));
            slot.due = match (slot.due, wanted) {
                (Some(old), Some(new)) => Some(old.min(new)),
                (old, new) => new.or(old),
            };
            if let Some(due) = slot.due {
                next = next.min(at(instant, due, tx));
            }
        }
    }

    // The morphs: one frame after another while any runs, the closed ones dropped at their end.
    // The menu panel, its sheet, and its floating dropdowns/context menus all share this loop.
    let (menu_running, menu_dropped) = menu::frame_due(state, instant);
    let mut arrange_running = false;
    let mut arrange_dropped = false;
    if let Some(session) = state.arrange.as_mut() {
        if let Some(morph) = session.popover_morph.as_ref() {
            let pose = morph.pose(instant);
            if pose.done && !morph.is_open() && !session.add_popover {
                session.popover_morph = None;
                arrange_dropped = true;
            } else if !pose.done {
                arrange_running = true;
            }
        }
    }
    let mut folder_running = false;
    let mut folder_dropped = false;
    if let Some(menu) = state.folder_menu.as_ref() {
        let pose = menu.morph.pose(instant);
        if pose.done && !menu.morph.is_open() {
            state.folder_menu = None;
            folder_dropped = true;
        } else if !pose.done {
            folder_running = true;
        }
    }
    let local_running = state.local_morphs.iter().any(|m| !m.morph.pose(instant).done);
    let local_before = state.local_morphs.len();
    // Popups (`fades`) remain mounted until closed; one-shot view/unfold pane transitions
    // retire as soon as they settle so they drop underlays and never block a repeat trigger.
    state.local_morphs.retain(|m| {
        let pose = m.morph.pose(instant);
        if m.morph.fades() {
            m.morph.is_open() || !pose.done
        } else {
            !pose.done
        }
    });
    let local_dropped = state.local_morphs.len() != local_before;
    #[cfg(target_os = "android")]
    let drawer_changed = state.app_drawer.poll(instant, tx);
    #[cfg(target_os = "android")]
    let drawer_running = state.app_drawer.has_active_animation(instant);
    #[cfg(not(target_os = "android"))]
    let (drawer_changed, drawer_running) = (false, false);
    changed |= drawer_changed;
    let running = menu_running || arrange_running || folder_running || local_running || drawer_running || state.morphs.iter().any(|m| !m.pose(instant).done);
    let finished_overlays: Vec<String> = state.morphs.iter()
        .filter(|m| m.is_overlay() && !m.is_open() && m.pose(instant).done)
        .map(|m| m.id.clone()).collect();
    let before = state.morphs.len();
    state.morphs.retain(|m| m.is_open() || !m.pose(instant).done);
    for id in finished_overlays {
        if state.closing_picker.as_deref() == Some(id.as_str()) {
            state.closing_picker = None;
        }
        state.clear_local_morphs(&id);
        changed |= state.with_dyn(&id, tx, |widget, act| widget.overlay_closed(act));
    }
    if running {
        tx.instant();
        next = tx.clock();
        changed = true;
    } else if state.morphing || menu_dropped || arrange_dropped || folder_dropped || local_dropped || state.morphs.len() != before {
        // The last frame: a closed surface leaves the tree or settles back on its tile.
        tx.instant();
        changed = true;
    }
    state.morphing = running;

    let had_toast = state.toasts.current.is_some();
    if let Some(until) = state.toasts.expire(instant) {
        next = next.min(at(instant, until, tx));
    }
    changed |= had_toast && state.toasts.current.is_none();
    if let Some(until) = state.settling_until {
        if instant >= until {
            state.settling_until = None;
            changed = true;
        } else {
            next = next.min(at(instant, until, tx));
        }
    }
    state.inspector.wants_keyboard.store(state.wants_keyboard(), Ordering::Release);
    pump_icon_requests(state, tx);
    if next.is_finite() {
        tx.wake_at(next);
    }
    changed
}

/// An SVG tinted and rasterized by the image cache, or an empty box of its size until it is.
pub(crate) fn svg_icon(state: &Host, markup: &str, size: f32, colour: Color) -> El {
    match state.svg(markup, size, colour) {
        Some(pixels) => el().size(size, size).pixels(&pixels),
        None => el().size(size, size),
    }
}

/// `logFrontend`: a line in the kernel's log under the frontend source.
pub(crate) fn log_frontend(state: &mut Host, message: &str) {
    state.call("frontend_log", json!({ "message": message }), Box::new(|_: &mut Host, _, _: &mut Tx| {}));
}

/// At most this many `shortcut_icon` requests run at once: the kernel allows four long
/// commands in flight, and a folder with many shortcuts must not overflow the remaining slots.
const MAX_ICON_REQUESTS: usize = 2;

/// Starts the next queued shortcut-icon requests while there is a free slot.
fn pump_icon_requests(state: &mut Host, tx: &mut Tx) {
    while state.icons_in_flight.get() < MAX_ICON_REQUESTS {
        let next = {
            let mut queue = state.wanted_icons.borrow_mut();
            if queue.is_empty() { None } else { Some(queue.remove(0)) }
        };
        let Some((target, icon)) = next else { break };
        request_icon(state, target, icon, tx);
    }
}

/// `shortcutIconUrl`: the kernel's 48 px BGRA icon (local shell icon, Steam/Epic icon, or cached
/// website favicon), turned RGBA.
fn request_icon(state: &mut Host, target: String, icon: String, _tx: &mut Tx) {
    let key = icon_cache_key(&target, &icon);
    let mut args = json!({ "target": target.clone(), "size": 48 });
    if !icon.is_empty() {
        args["icon"] = json!(icon.clone());
    }
    state.icons_in_flight.set(state.icons_in_flight.get() + 1);
    state.call_long(
        "shortcut_icon",
        args,
        Duration::from_secs(12),
        Box::new(move |state: &mut Host, result, tx: &mut Tx| {
            state.icons_in_flight.set(state.icons_in_flight.get().saturating_sub(1));
            let parsed = match result {
                Ok(icon) => (
                    icon["width"].as_u64(),
                    icon["height"].as_u64(),
                    icon["bgra"].as_str().map(str::to_string),
                ),
                Err(error) if error.starts_with("busy") => {
                    state.wanted_icons.borrow_mut().insert(0, (target, icon));
                    tx.wake_after(Duration::from_millis(120));
                    return;
                }
                Err(_) => (None, None, None),
            };
            if let (Some(w), Some(h), Some(bgra)) = parsed {
                use base64::Engine;
                if let Ok(mut bytes) = base64::engine::general_purpose::STANDARD.decode(bgra.as_bytes()) {
                    for pixel in bytes.chunks_exact_mut(4) {
                        pixel.swap(0, 2);
                    }
                    let pixels = Pixels::new();
                    pixels.set(w as u32, h as u32, bytes.clone());
                    let entry = CachedIcon {
                        w: w as u32,
                        h: h as u32,
                        rgba: bytes.into(),
                        color: pixels,
                    };
                    state.icons.borrow_mut().insert(key, Some(entry));
                }
            }
            pump_icon_requests(state, tx);
            tx.wake_at(tx.clock());
        }),
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn instance_ids_are_uuid_shaped() {
        assert_eq!(super::uuid_like().len(), 36);
    }

    #[test]
    fn desk_insets_follow_the_safe_area() {
        // OnePlus Pad 2 at 2.625: the status bar reports ~41 pt of top inset and the gesture bar
        // ~46 pt at the bottom. The desk must start below the first and end above the second,
        // leaving room for the App Drawer pill in that bottom band — Micrographics' first run used
        // to be drawn under the status bar at `y = DESK_INSET`.
        let [top, right, bottom, left] = super::desk_insets_from_safe_area([41.0, 0.0, 46.0, 0.0]);
        assert_eq!((top, bottom), (53.0, 104.0));
        assert_eq!((left, right), (super::DESK_INSET, super::DESK_INSET));
        assert!(top > 41.0 && bottom > 46.0, "system chrome keeps its room");
        // A tablet that reports no insets still keeps the desk above the App Drawer pill's band:
        // the pill is ours and sits on every Android window, reported or not.
        assert_eq!(
            super::desk_insets_from_safe_area([0.0, 0.0, 0.0, 0.0]),
            [super::DESK_INSET, super::DESK_INSET, 58.0, super::DESK_INSET]
        );
        // Negative or not-yet-reported insets never pull the desk outward.
        assert_eq!(
            super::desk_insets_from_safe_area([-40.0, -40.0, -40.0, -40.0]),
            [super::DESK_INSET; 4]
        );
    }

    #[test]
    fn a_face_is_a_position_field_and_anything_else_a_setting() {
        assert!(super::position_fields(&serde_json::json!({ "op": "x", "id": "c", "version": "rings" })));
        assert!(!super::position_fields(&serde_json::json!({ "op": "x", "id": "t", "expanded": true })));
    }

    #[test]
    fn small_wheel_travel_adds_up_to_a_notch_and_keeps_the_rest() {
        assert_eq!(super::take_notches(0.0, 120.0), (1, 0.0));
        assert_eq!(super::take_notches(0.0, -240.0), (-2, 0.0));
        // A touchpad: 30 + 30 + 30 is not yet a notch, the fourth makes one.
        let (n, carry) = super::take_notches(0.0, 30.0);
        assert_eq!((n, carry), (0, 30.0));
        let (n, carry) = super::take_notches(carry, 90.0);
        assert_eq!((n, carry), (1, 0.0));
        // Turning back cancels what is carried instead of stepping.
        assert_eq!(super::take_notches(100.0, -30.0), (0, 70.0));
    }

    #[test]
    fn tint_mono_keeps_dark_icons_visible_on_dark_and_light_surfaces() {
        let rgba = [0u8, 0, 0, 255, 255, 255, 255, 255, 120, 40, 200, 0];
        let on_dark = super::tint_mono_rgba(&rgba, rune::Color::WHITE);
        // Opaque black pixel stays clearly legible on a dark card (>= 110 brightness).
        assert!(on_dark[0] >= 110 && on_dark[0] == on_dark[1] && on_dark[1] == on_dark[2]);
        assert_eq!(on_dark[3], 255);
        // Opaque white pixel stays brighter than black pixel (internal detail preserved).
        assert!(on_dark[4] > on_dark[0]);
        // Transparent pixel stays transparent.
        assert_eq!(&on_dark[8..12], &[0, 0, 0, 0]);

        let ink = rune::color::hex("#1e2230").unwrap();
        let on_light = super::tint_mono_rgba(&rgba, ink);
        // White pixel on a light surface stays dark enough to read (<= 160).
        assert!(on_light[4] <= 160 && on_light[0] < on_light[4]);
    }
}

#[cfg(test)]
mod redraw_tests {
    use super::*;
    use crate::widget::{Act, Init, Widget, WidgetType};

    struct Probe {
        redraws: bool,
    }

    impl Widget for Probe {
        fn content(&self, _: &crate::widget::View<'_>) -> Option<El> {
            None
        }

        fn on_event(&mut self, _: &str, _: &Value, _: bool, act: &mut Act<'_>) {
            if self.redraws {
                act.redraw();
            }
        }
    }

    static PROBE: WidgetType = WidgetType {
        id: "probe",
        events: &["probe-event"],
        make: |_: &Init<'_>| Box::new(Probe { redraws: false }),
        settings: None,
        overlay_only: false,
    };
    static TYPES: &[&WidgetType] = &[&PROBE];

    #[test]
    fn plain_widget_dispatch_cannot_report_foreground_visibility() {
        let mut tx = Tx::default();
        assert!(!Act::new("probe", &mut tx).can_report_visibility());
        assert!(!crate::desktop_host::can_report_visibility(0, Placement {
            x: 0.0, y: 0.0, w: 200.0, h: 180.0,
        }));
    }

    // r[shell.redraw-on-change]: the host is one full-screen window, so an event that
    // changes nothing on screen must not present a frame.
    #[test]
    fn an_event_no_widget_draws_for_presents_no_frame() {
        let mut host = Host::new(crate::inspector::Inspector::new().unwrap(), None, (800.0, 600.0), 1.0, Default::default(), TYPES);
        let mut tx = Tx::default();
        host.widgets.insert("quiet".into(), Slot { gen: 1, ty: &PROBE, widget: Box::new(Probe { redraws: false }), visible: true, due: None });
        assert!(!host.deliver_event("probe-event", &serde_json::json!({}), false, &mut tx));
        assert!(!host.deliver_event("nobody-listens", &serde_json::json!({}), false, &mut tx));
        host.widgets.insert("drawn".into(), Slot { gen: 2, ty: &PROBE, widget: Box::new(Probe { redraws: true }), visible: true, due: None });
        assert!(host.deliver_event("probe-event", &serde_json::json!({}), false, &mut tx));
    }

    #[test]
    fn widget_local_morphs_open_close_and_reverse_through_the_host() {
        let mut host = Host::new(crate::inspector::Inspector::new().unwrap(), Some(crate::desk::Layout::empty()), (800.0, 600.0), 1.0, Default::default(), TYPES);
        host.widgets.insert("probe".into(), Slot { gen: 1, ty: &PROBE, widget: Box::new(Probe { redraws: false }), visible: false, due: None });
        let mut tx = Tx::default();
        let target = Placement { x: 100.0, y: 40.0, w: 232.0, h: 120.0 };
        let origin = Placement { x: 300.0, y: 120.0, w: 20.0, h: 20.0 };
        host.open_local_morph("probe", "popup", target, origin, 9.0, 11.0, LocalMorphKind::Popup, &mut tx);
        let local = host.local_morph("probe", "popup").expect("popup morph exists");
        assert!(local.morph.is_open() && local.morph.fades() && local.morph.frame == target);
        host.close_local_morph("probe", "popup", &mut tx);
        assert!(!host.local_morph("probe", "popup").unwrap().morph.is_open());
        // A second open while the close runs turns round from the live pose.
        host.open_local_morph("probe", "popup", target, origin, 9.0, 11.0, LocalMorphKind::Popup, &mut tx);
        assert!(host.local_morph("probe", "popup").unwrap().morph.is_open());
        // A view transition with a new origin starts fresh after it settled.
        let main = Placement { x: 257.0, y: 0.0, w: 523.0, h: 620.0 };
        let first = Placement { x: 257.0, y: 140.0, w: 200.0, h: 58.0 };
        let second = Placement { x: 257.0, y: 300.0, w: 200.0, h: 58.0 };
        host.open_local_morph("probe", "pane", main, first, 9.0, 0.0, LocalMorphKind::View, &mut tx);
        assert!(!host.local_morph("probe", "pane").unwrap().morph.fades());
        std::thread::sleep(std::time::Duration::from_millis(520));
        host.open_local_morph("probe", "pane", main, second, 9.0, 0.0, LocalMorphKind::View, &mut tx);
        let pane = host.local_morph("probe", "pane").unwrap();
        assert_eq!(pane.morph.tile, second, "a settled transition restarts from the newly clicked origin");
        assert!(pane.morph.pose(Instant::now()).progress < 1.0);
    }

    #[test]
    fn settled_unfold_restarts_from_same_geometry_and_retires_in_poll() {
        let mut host = Host::new(crate::inspector::Inspector::new().unwrap(), Some(crate::desk::Layout::empty()), (800.0, 600.0), 1.0, Default::default(), TYPES);
        let mut init_tx = Tx::default();
        let _ = poll(&mut host, 0.0, &mut init_tx);
        host.widgets.insert("probe".into(), Slot { gen: 1, ty: &PROBE, widget: Box::new(Probe { redraws: false }), visible: false, due: None });
        let mut tx = Tx::default();
        let target = Placement { x: 200.0, y: 80.0, w: 540.0, h: 480.0 };
        let origin = Placement { x: 210.0, y: 90.0, w: 110.0, h: 110.0 };
        // Also open a popup to verify popups stay alive once settled while unfolds retire.
        host.open_local_morph("probe", "popup", Placement { x: 100.0, y: 40.0, w: 200.0, h: 100.0 }, origin, 8.0, 10.0, LocalMorphKind::Popup, &mut tx);
        host.open_local_morph("probe", "pane", target, origin, 9.0, 0.0, LocalMorphKind::Unfold, &mut tx);
        std::thread::sleep(std::time::Duration::from_millis(520));
        // Even before poll retires it, re-triggering the exact same slot (e.g. grid slot 0 -> subfolder slot 0
        // or clicking `+` tab twice) must start a fresh unfold instead of snapping via same_geom early return.
        host.open_local_morph("probe", "pane", target, origin, 9.0, 0.0, LocalMorphKind::Unfold, &mut tx);
        let restarted = host.local_morph("probe", "pane").expect("unfold restarted");
        assert!(restarted.morph.pose(Instant::now()).progress < 0.5, "same-geometry unfold must restart fresh");
        // Once settled, poll retires the one-shot unfold so no immortal entry lingers, while the popup stays open.
        std::thread::sleep(std::time::Duration::from_millis(520));
        let mut poll_tx = Tx::default();
        let _ = poll(&mut host, 0.0, &mut poll_tx);
        assert!(host.local_morph("probe", "pane").is_none(), "settled unfold must be retired by poll");
        assert!(host.local_morph("probe", "popup").is_some(), "settled open popup must stay alive until closed");
    }

    #[test]
    fn redraw_probe_is_opt_in_and_cancels_when_the_window_is_hidden() {
        let mut host = Host::new(crate::inspector::Inspector::new().unwrap(), None, (800.0, 600.0), 1.0, Default::default(), TYPES);
        let mut tx = Tx::default();
        assert!(host.redraw_probe.is_none());
        assert!(!host.inspector.probe_active.load(Ordering::Acquire));
        host.start_redraw_probe(30, false).unwrap();
        assert!(host.inspector.probe_active.load(Ordering::Acquire));
        assert!(host.start_redraw_probe(30, false).is_err());
        host.set_window_shown(false, &mut tx);
        assert!(host.redraw_probe.is_none());
        assert!(!host.inspector.probe_active.load(Ordering::Acquire));
        assert!(host.start_redraw_probe(30, false).is_err());
        host.set_window_shown(true, &mut tx);
        assert!(host.redraw_probe.is_none(), "showing the desk must not silently restart a probe");
        assert!(host.inspector.window_shown.load(Ordering::Acquire));
    }

    #[test]
    fn forced_redraw_probe_runs_while_covered_and_restores_on_stop() {
        let mut host = Host::new(crate::inspector::Inspector::new().unwrap(), None, (800.0, 600.0), 1.0, Default::default(), TYPES);
        let mut tx = Tx::default();
        host.set_window_shown(false, &mut tx);
        assert!(host.start_redraw_probe(30, false).is_err());
        host.start_redraw_probe(30, true).unwrap();
        assert!(host.probe_forced);
        assert!(host.inspector.probe_active.load(Ordering::Acquire));
        // Concurrent cover notifications must not abort an active forced probe.
        host.set_window_shown(false, &mut tx);
        assert!(host.redraw_probe.is_some());
        assert!(host.probe_forced);
        assert!(host.stop_redraw_probe());
        assert!(!host.probe_forced);
        assert!(!host.inspector.probe_active.load(Ordering::Acquire));
    }

    #[test]
    fn overlay_routes_wheel_respects_surface_epoch_and_escape_lifo() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct OverlayProbe {
            inner_popup: bool,
            wheels: Arc<Mutex<Vec<(f32, f32, f32, bool)>>>,
            closed_count: Arc<Mutex<usize>>,
        }
        impl Widget for OverlayProbe {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn overlay(&self, _: &crate::widget::View<'_>) -> Option<El> { Some(el().size(10.0, 10.0)) }
            fn overlay_wheel(&mut self, x: f32, y: f32, delta: f32, touchpad: bool, _: &mut Act<'_>) -> bool {
                self.wheels.lock().unwrap().push((x, y, delta, touchpad));
                true
            }
            fn overlay_closed(&mut self, _: &mut Act<'_>) {
                *self.closed_count.lock().unwrap() += 1;
            }
            fn escape(&mut self, _: &mut Act<'_>) -> bool {
                if self.inner_popup {
                    self.inner_popup = false;
                    return true;
                }
                false
            }
        }
        let wheels = Arc::new(Mutex::new(Vec::new()));
        let closed_count = Arc::new(Mutex::new(0usize));
        static OVERLAY_TY: WidgetType = WidgetType {
            id: "clock",
            events: &[],
            make: |_: &Init<'_>| Box::new(OverlayProbe::default()),
            settings: None,
            overlay_only: false,
        };
        static OVERLAY_TYPES: &[&WidgetType] = &[&OVERLAY_TY];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::empty()),
            (1280.0, 720.0),
            1.0,
            Default::default(),
            OVERLAY_TYPES,
        );
        host.widgets.insert(
            "clock".into(),
            Slot {
                gen: 1,
                ty: &OVERLAY_TY,
                widget: Box::new(OverlayProbe {
                    inner_popup: true,
                    wheels: wheels.clone(),
                    closed_count: closed_count.clone(),
                }),
                visible: false,
                due: None,
            },
        );
        let mut tx = Tx::default();
        let initial_epoch = host.inspector.surface_epoch.load(Ordering::Acquire);
        host.open_overlay("clock", Placement { x: 60.0, y: 0.0, w: 90.0, h: 60.0 }, 75.0, (320.0, 330.0), &mut tx);
        let open_epoch = host.inspector.surface_epoch.load(Ordering::Acquire);
        assert!(open_epoch > initial_epoch);
        assert_eq!(host.open.as_deref(), Some("clock"));
        assert!(host.widgets.get("clock").unwrap().visible);

        // Stale epoch is dropped without invoking overlay_wheel.
        let frame = host.morphs.iter().find(|m| m.id == "clock").unwrap().frame;
        assert!(!host.wheel(initial_epoch, frame.x + 20.0, frame.y + 30.0, 60.0, true, &mut tx));
        assert!(wheels.lock().unwrap().is_empty());

        // Matching epoch delivers popup-local coordinates and preserves sub-notch touchpad deltas.
        assert!(host.wheel(open_epoch, frame.x + 20.0, frame.y + 30.0, 45.0, true, &mut tx));
        assert_eq!(wheels.lock().unwrap().as_slice(), &[(20.0, 30.0, 45.0, true)]);

        // First Escape closes the inner popup, keeping the overlay open; second closes the overlay.
        let esc = rune::KeyEvent { key: rune::Key::Escape, mods: Default::default() };
        assert!(on_key(&mut host, &esc, &mut tx));
        assert_eq!(host.open.as_deref(), Some("clock"));
        assert!(on_key(&mut host, &esc, &mut tx));
        assert_eq!(host.open, None);
        assert!(host.inspector.surface_epoch.load(Ordering::Acquire) > open_epoch);
    }

    #[test]
    fn ambient_widgets_stay_out_of_docks_receive_capabilities_and_wheel_hits() {
        use std::sync::{Arc, Mutex};
        struct DockWidget;
        impl Widget for DockWidget {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn capabilities(&self) -> &'static [&'static str] { &["time", "date"] }
        }
        struct AmbientProbe {
            cancelled: Arc<Mutex<usize>>,
            wheels: Arc<Mutex<Vec<i32>>>,
        }
        impl Widget for AmbientProbe {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn is_ambient(&self) -> bool { true }
            fn ambient_wheel_contains(&self, x: f32, y: f32) -> bool {
                x >= 100.0 && x <= 300.0 && y >= 40.0 && y <= 140.0
            }
            fn wheel(&mut self, notches: i32, _: bool, _: &mut Act<'_>) -> bool {
                self.wheels.lock().unwrap().push(notches);
                true
            }
            fn arrange_commit_ops(&self, _: Placement) -> Option<Vec<Value>> {
                Some(vec![json!({ "op": "position", "id": "micrographics", "x": 42, "y": 16 })])
            }
            fn arrange_cancel(&mut self) {
                *self.cancelled.lock().unwrap() += 1;
            }
        }
        static DOCK_TY: WidgetType = WidgetType {
            id: "clock",
            events: &[],
            make: |_: &Init<'_>| Box::new(DockWidget),
            settings: None,
            overlay_only: false,
        };
        static AMBIENT_TY: WidgetType = WidgetType {
            id: "micrographics",
            events: &[],
            make: |_: &Init<'_>| Box::new(AmbientProbe { cancelled: Default::default(), wheels: Default::default() }),
            settings: None,
            overlay_only: false,
        };
        static BOTH: &[&WidgetType] = &[&DOCK_TY, &AMBIENT_TY];
        let cancelled = Arc::new(Mutex::new(0usize));
        let wheels = Arc::new(Mutex::new(Vec::new()));
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::from_event(&json!({
                "rev": 1, "instance": "t",
                "config": { "positions": { "clock": { "x": 500, "y": 10, "w": 200, "h": 180 }, "micrographics": { "x": 10, "y": 10 } } }
            })).unwrap()),
            (1280.0, 720.0),
            1.0,
            Default::default(),
            BOTH,
        );
        host.widgets.insert("clock".into(), Slot { gen: 1, ty: &DOCK_TY, widget: Box::new(DockWidget), visible: false, due: None });
        host.widgets.insert("micrographics".into(), Slot {
            gen: 2,
            ty: &AMBIENT_TY,
            widget: Box::new(AmbientProbe { cancelled: cancelled.clone(), wheels: wheels.clone() }),
            visible: false,
            due: None,
        });
        let desk = host.desk().unwrap();
        let tiles = host.card_tiles(&desk);
        let docks = host.docks(&desk, &tiles);
        assert_eq!(docks.len(), 1, "ambient widget must not appear as a dock obstacle");
        assert_eq!(docks[0].id, "clock");
        assert_eq!(docks[0].capabilities, vec!["time", "date"]);

        let mut tx = Tx::default();
        let epoch = host.inspector.surface_epoch.load(Ordering::Acquire);
        assert!(host.wheel(epoch, 150.0, 80.0, -120.0, false, &mut tx));
        assert_eq!(wheels.lock().unwrap().as_slice(), &[-1]);
        assert!(!host.wheel(epoch, 20.0, 20.0, -120.0, false, &mut tx));

        host.start_arrange(&mut tx);
        assert!(host.arrange.as_ref().unwrap().drafts.contains_key("clock"));
        assert!(!host.arrange.as_ref().unwrap().drafts.contains_key("micrographics"));
        host.finish_arrange(false, &mut tx);
        assert_eq!(*cancelled.lock().unwrap(), 1);
    }

    #[test]
    fn backdrop_releases_pixels_when_theme_blur_drops_to_zero() {
        static EMPTY_TYPES: &[&WidgetType] = &[];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::from_event(&json!({ "rev": 1, "config": { "theme": { "id": "sea-glass", "schemaVersion": 4 } } })).unwrap()),
            (1280.0, 720.0),
            1.5,
            Default::default(),
            EMPTY_TYPES,
        );
        host.backdrop.set(8, 8, vec![42; 8 * 8 * 4]);
        host.backdrop_for = Some((
            crate::wallpaper::Source {
                path: String::new(),
                placement: crate::wallpaper::Placement::Center,
                colour: [0, 0, 0],
            },
            8.0f32.to_bits(),
            (1920, 1080),
            1.5f32.to_bits(),
        ));
        assert!(host.theme().blur <= 0.0);
        host.refresh_backdrop();
        assert_eq!(host.backdrop.size(), (0, 0));
        assert!(host.backdrop_for.is_none());
    }

    #[test]
    fn glass_wallpaper_and_static_backdrop_stay_mutually_exclusive() {
        static EMPTY_TYPES: &[&WidgetType] = &[];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::from_event(&json!({ "rev": 1, "config": { "theme": { "id": "liquid-glass", "schemaVersion": 6 } } })).unwrap()),
            (1280.0, 720.0),
            1.5,
            Default::default(),
            EMPTY_TYPES,
        );
        // Switching into Liquid Glass immediately drops any stale static blurred wallpaper copy.
        host.backdrop.set(8, 8, vec![42; 8 * 8 * 4]);
        host.backdrop_for = Some((
            crate::wallpaper::Source { path: String::new(), placement: crate::wallpaper::Placement::Center, colour: [0, 0, 0] },
            16.0f32.to_bits(),
            (1920, 1080),
            1.5f32.to_bits(),
        ));
        assert!(host.theme().uses_glass_shader());
        host.refresh_backdrop();
        assert_eq!(host.backdrop.size(), (0, 0));
        assert!(host.backdrop_for.is_none());

        // Switching back to Nothing Classic immediately releases the crisp mip-chain glass wallpaper.
        host.glass_wallpaper = Some(Arc::new(crate::wallpaper::GlassWallpaper {
            width: 4,
            height: 4,
            mips: vec![(4, 4, vec![255; 64])],
            avg_luma: 0.5,
            generation: 1,
        }));
        host.glass_wallpaper_for = Some((
            crate::wallpaper::Source { path: String::new(), placement: crate::wallpaper::Placement::Center, colour: [0, 0, 0] },
            (1920, 1080),
        ));
        let classic = Layout::from_event(&json!({ "rev": 2, "config": { "theme": { "id": "nothing-dark", "schemaVersion": 6 } } })).unwrap();
        let _ = host.accept_layout(classic);
        host.refresh_backdrop();
        assert!(host.glass_wallpaper.is_none());
        assert!(host.glass_wallpaper_for.is_none());
    }

    #[test]
    fn sea_glass_grain_stays_within_512_device_pixels_and_clears_when_off() {
        static EMPTY_TYPES: &[&WidgetType] = &[];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::from_event(&json!({ "rev": 1, "config": { "theme": { "id": "sea-glass", "schemaVersion": 4 } } })).unwrap()),
            (1920.0, 1080.0),
            1.5,
            Default::default(),
            EMPTY_TYPES,
        );
        host.refresh_grain();
        let (gw, gh) = host.grain.size();
        assert!(gw > 0 && gh > 0 && gw <= 512 && gh <= 512, "grain {gw}x{gh} must fit inside 512x512 atlas");

        let flat = Layout::from_event(&json!({ "rev": 2, "config": { "theme": { "id": "nothing-dark", "schemaVersion": 4 } } })).unwrap();
        let _ = host.accept_layout(flat);
        assert_eq!(host.grain.size(), (0, 0));
    }

    #[test]
    fn overlay_frame_clamps_to_canvas_and_overlay_only_mounts_without_card() {
        use std::sync::{Arc, Mutex};
        let clamped = Host::overlay_frame(
            Placement { x: 0.0, y: 0.0, w: 80.0, h: 80.0 },
            (380.0, 536.0),
            (400.0, 400.0),
        );
        assert!(clamped.x >= 10.0 && clamped.y >= 10.0);
        assert!(clamped.x + clamped.w <= 390.0 + 0.01);
        assert!(clamped.y + clamped.h <= 390.0 + 0.01);

        #[derive(Default)]
        struct FullOverlay {
            keys: Arc<Mutex<Vec<rune::Key>>>,
        }
        impl Widget for FullOverlay {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn overlay(&self, _: &crate::widget::View<'_>) -> Option<El> { Some(el().size(100.0, 100.0)) }
            fn on_event(&mut self, name: &str, _: &Value, _: bool, act: &mut Act<'_>) {
                if name == "explorer-open" {
                    act.open_canvas_overlay((960.0, 620.0));
                    act.redraw();
                }
            }
            fn key(&mut self, event: &rune::KeyEvent, _: &mut Act<'_>) -> bool {
                self.keys.lock().unwrap().push(event.key.clone());
                true
            }
        }
        static FULL_TY: WidgetType = WidgetType {
            id: "explorer",
            events: &["explorer-open"],
            make: |_: &Init<'_>| Box::new(FullOverlay::default()),
            settings: None,
            overlay_only: true,
        };
        static FULL_TYPES: &[&WidgetType] = &[&FULL_TY];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::empty()),
            (1280.0, 720.0),
            1.0,
            Default::default(),
            FULL_TYPES,
        );
        let keys = Arc::new(Mutex::new(Vec::new()));
        host.widgets.insert(
            "explorer".into(),
            Slot {
                gen: 1,
                ty: &FULL_TY,
                widget: Box::new(FullOverlay { keys: keys.clone() }),
                visible: false,
                due: None,
            },
        );
        let mut tx = Tx::default();
        assert!(host.deliver_event("explorer-open", &json!(""), false, &mut tx));
        assert_eq!(host.open.as_deref(), Some("explorer"));
        assert!(host.widget_view("explorer").is_some(), "overlay_only widgets must resolve widget_view for virtual_rows");
        let down = rune::KeyEvent { key: rune::Key::Down, mods: Default::default() };
        assert!(on_key(&mut host, &down, &mut tx));
        assert_eq!(keys.lock().unwrap().as_slice(), &[rune::Key::Down]);
    }

    #[test]
    fn apply_display_metrics_relayouts_without_resetting_widgets_or_state() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        struct CountingWidget {
            counter: Arc<AtomicUsize>,
        }
        impl Widget for CountingWidget {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> {
                Some(el().size(80.0, 80.0))
            }
            fn surface(&self, _: &crate::widget::View<'_>) -> Option<crate::widget::Surface> {
                Some(crate::widget::Surface { size: SurfaceSize::Box(320.0, 240.0), nest: None })
            }
        }
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        static TEST_TY: WidgetType = WidgetType {
            id: "clock",
            events: &[],
            make: |_: &Init<'_>| {
                let c = Arc::new(AtomicUsize::new(COUNTER.fetch_add(1, Ordering::Relaxed) + 1));
                Box::new(CountingWidget { counter: c })
            },
            settings: None,
            overlay_only: false,
        };
        static TYPES: &[&WidgetType] = &[&TEST_TY];

        let layout = Layout::from_event(&json!({
            "rev": 1,
            "config": {
                "theme": { "id": "sea-glass", "schemaVersion": 5 },
                "positions": {
                    "clock": { "anchor": "tr", "ax": 100.0, "ay": 0.0, "w": 200.0, "h": 180.0, "x": 0.0, "y": 0.0 }
                }
            }
        })).unwrap();
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(layout),
            (1024.0, 768.0),
            1.0,
            Default::default(),
            TYPES,
        );
        let _ = host.sync_widgets();
        let gen_before = host.widgets.get("clock").unwrap().gen;
        let counter_before = host.widget::<CountingWidget>("clock").unwrap().counter.load(Ordering::Relaxed);
        let mut tx = Tx::default();
        crate::menu::toggle(&mut host, &mut tx);
        let desk_before = host.desk().unwrap();
        let tile_before = host.card_tiles(&desk_before)[0];
        // On 1024-wide canvas (desk_area width = 968, left = 28): tr ax=100, w=200 => x = 28 + 968 - 100 - 200 = 696
        assert!((tile_before.x - 696.0).abs() < 0.5, "unexpected 1024 tile_before: {tile_before:?}");

        // Reject degenerate dimensions / scales without corrupting state.
        assert!(!host.apply_display_metrics((0, 0), 1.5, &mut tx));
        assert!(!host.apply_display_metrics((1920, 1080), 0.0, &mut tx));
        assert!(!host.apply_display_metrics((1920, 1080), f32::NAN, &mut tx));
        assert_eq!(host.canvas, (1024.0, 768.0));
        assert_eq!(host.scale, 1.0);

        // Transition from 1024x768 @ 1.0 to 1920x1080 @ 1.5 -> logical canvas 1280x720.
        assert!(host.apply_display_metrics((1920, 1080), 1.5, &mut tx));
        assert_eq!(host.canvas, (1280.0, 720.0));
        assert_eq!(host.scale, 1.5);
        // Repeating the same metrics is a strict no-op.
        assert!(!host.apply_display_metrics((1920, 1080), 1.5, &mut tx));

        // r[desk.relayout-not-reset]: widget identity and state survive intact, while corner-anchored placement updates.
        assert_eq!(host.widgets.get("clock").unwrap().gen, gen_before);
        assert_eq!(host.widget::<CountingWidget>("clock").unwrap().counter.load(Ordering::Relaxed), counter_before);
        let desk_after = host.desk().unwrap();
        let tile_after = host.card_tiles(&desk_after)[0];
        // On 1280-wide canvas (desk_area width = 1224, left = 28): tr ax=100, w=200 => x = 28 + 1224 - 100 - 200 = 952
        assert!((tile_after.x - 952.0).abs() < 0.5, "unexpected 1280 tile_after: {tile_after:?}");
        // Open side menu realigns to the new right edge of 1280x720.
        let panel = host.menu.panel_morph.as_ref().unwrap();
        let (expected_frame, expected_opener) = crate::menu::panel_geometry((1280.0, 720.0));
        assert_eq!(panel.frame, expected_frame);
        assert_eq!(panel.tile, expected_opener);
    }

    #[test]
    fn apply_display_metrics_handles_dpi_only_change_with_same_physical_size() {
        static EMPTY_TYPES: &[&WidgetType] = &[];
        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::from_event(&json!({ "rev": 1, "config": { "theme": { "id": "sea-glass", "schemaVersion": 5 } } })).unwrap()),
            (1920.0, 1080.0),
            1.0,
            Default::default(),
            EMPTY_TYPES,
        );
        let grain_before = host.grain_made_for;
        let mut tx = Tx::default();
        assert!(host.apply_display_metrics((1920, 1080), 1.5, &mut tx));
        assert_eq!(host.canvas, (1280.0, 720.0));
        assert_eq!(host.scale, 1.5);
        assert_ne!(host.grain_made_for, grain_before, "grain texture must regenerate when DPI scale changes");
    }

    #[test]
    fn stacked_file_picker_preserves_open_card_and_menu_with_lifo_escape() {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct CallerWidget {
            picked: Arc<Mutex<Vec<Result<Option<String>, String>>>>,
        }
        impl Widget for CallerWidget {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn surface(&self, _: &crate::widget::View<'_>) -> Option<crate::widget::Surface> {
                Some(crate::widget::Surface { size: SurfaceSize::Box(360.0, 420.0), nest: None })
            }
            fn on_event(&mut self, name: &str, _: &Value, _: bool, act: &mut Act<'_>) {
                if name == "ask-pick" {
                    let sink = self.picked.clone();
                    act.pick_file::<CallerWidget>("Pick test", false, move |_, res, _| {
                        sink.lock().unwrap().push(res);
                    });
                }
            }
        }

        #[derive(Default)]
        struct PickerWidget {
            active_id: Option<u64>,
            inner_popup: bool,
            keys: Arc<Mutex<Vec<rune::Key>>>,
            wheels: Arc<Mutex<Vec<f32>>>,
        }
        impl Widget for PickerWidget {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn overlay(&self, _: &crate::widget::View<'_>) -> Option<El> { Some(el().size(200.0, 200.0)) }
            fn can_pick_files(&self) -> bool { true }
            fn start_file_pick(&mut self, req: crate::widget::FilePickRequest, act: &mut Act<'_>) -> bool {
                self.active_id = Some(req.id);
                self.inner_popup = true;
                act.open_canvas_overlay((900.0, 600.0));
                true
            }
            fn cancel_file_pick(&mut self, id: u64, _: &mut Act<'_>) {
                if self.active_id == Some(id) {
                    self.active_id = None;
                    self.inner_popup = false;
                }
            }
            fn escape(&mut self, _: &mut Act<'_>) -> bool {
                if self.inner_popup {
                    self.inner_popup = false;
                    return true;
                }
                false
            }
            fn key(&mut self, ev: &rune::KeyEvent, act: &mut Act<'_>) -> bool {
                self.keys.lock().unwrap().push(ev.key.clone());
                if ev.key == rune::Key::Enter {
                    if let Some(id) = self.active_id.take() {
                        act.complete_file_pick(id, Some("C:\\tmp\\demo.txt".into()));
                        return true;
                    }
                }
                true
            }
            fn overlay_wheel(&mut self, _: f32, _: f32, delta: f32, _: bool, _: &mut Act<'_>) -> bool {
                self.wheels.lock().unwrap().push(delta);
                true
            }
        }

        static CALLER_TY: WidgetType = WidgetType {
            id: "clock",
            events: &["ask-pick"],
            make: |_: &Init<'_>| Box::new(CallerWidget::default()),
            settings: None,
            overlay_only: false,
        };
        static PICKER_TY: WidgetType = WidgetType {
            id: "picker",
            events: &[],
            make: |_: &Init<'_>| Box::new(PickerWidget::default()),
            settings: None,
            overlay_only: true,
        };
        static TYPES: &[&WidgetType] = &[&CALLER_TY, &PICKER_TY];

        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::empty()),
            (1280.0, 720.0),
            1.0,
            Default::default(),
            TYPES,
        );
        let picked = Arc::new(Mutex::new(Vec::new()));
        let keys = Arc::new(Mutex::new(Vec::new()));
        let wheels = Arc::new(Mutex::new(Vec::new()));
        host.widgets.insert("clock".into(), Slot {
            gen: 1,
            ty: &CALLER_TY,
            widget: Box::new(CallerWidget { picked: picked.clone() }),
            visible: false,
            due: None,
        });
        host.widgets.insert("picker".into(), Slot {
            gen: 2,
            ty: &PICKER_TY,
            widget: Box::new(PickerWidget { active_id: None, inner_popup: false, keys: keys.clone(), wheels: wheels.clone() }),
            visible: false,
            due: None,
        });
        let mut tx = Tx::default();
        host.open_card("clock", &mut tx);
        assert_eq!(host.open.as_deref(), Some("clock"));

        // Request file pick from open card: card stays open while picker stacks on top.
        host.deliver_event("ask-pick", &json!({}), false, &mut tx);
        assert_eq!(host.open.as_deref(), Some("clock"));
        assert!(host.file_pick.is_some());
        assert!(host.wants_keyboard());

        // Wheel inside picker frame routes to picker even when menu is open.
        host.menu.open = true;
        let epoch = host.inspector.surface_epoch.load(Ordering::Acquire);
        let frame = host.morphs.iter().find(|m| m.id == "picker").unwrap().frame;
        assert!(host.wheel(epoch, frame.x + 10.0, frame.y + 10.0, -120.0, false, &mut tx));
        assert_eq!(wheels.lock().unwrap().as_slice(), &[-120.0]);

        // First Escape closes picker's inner popup; second cancels picker without closing card or menu!
        let esc = rune::KeyEvent { key: rune::Key::Escape, mods: Default::default() };
        assert!(on_key(&mut host, &esc, &mut tx));
        assert!(host.file_pick.is_some());
        assert!(on_key(&mut host, &esc, &mut tx));
        assert!(host.file_pick.is_none());
        assert_eq!(host.open.as_deref(), Some("clock"), "cancelling picker must not close underlying card");
        assert!(host.menu.open, "cancelling picker must not close underlying side menu");
        assert_eq!(picked.lock().unwrap().as_slice(), &[Ok(None)]);

        // Confirming via Enter delivers the chosen path to caller and leaves card open.
        host.deliver_event("ask-pick", &json!({}), false, &mut tx);
        let enter = rune::KeyEvent { key: rune::Key::Enter, mods: Default::default() };
        assert!(on_key(&mut host, &enter, &mut tx));
        assert!(host.file_pick.is_none());
        assert_eq!(host.open.as_deref(), Some("clock"));
        assert_eq!(
            picked.lock().unwrap().as_slice(),
            &[Ok(None), Ok(Some("C:\\tmp\\demo.txt".to_string()))]
        );
    }

    #[test]
    fn file_pick_skips_a_picker_whose_module_is_disabled() {
        #[derive(Default)]
        struct PickerWidget {
            active_id: Option<u64>,
        }
        impl Widget for PickerWidget {
            fn content(&self, _: &crate::widget::View<'_>) -> Option<El> { None }
            fn can_pick_files(&self) -> bool { true }
            fn start_file_pick(&mut self, req: crate::widget::FilePickRequest, _: &mut Act<'_>) -> bool {
                self.active_id = Some(req.id);
                true
            }
            fn cancel_file_pick(&mut self, id: u64, _: &mut Act<'_>) {
                if self.active_id == Some(id) {
                    self.active_id = None;
                }
            }
        }

        static PICKER_TY: WidgetType = WidgetType {
            id: "explorer",
            events: &[],
            make: |_: &Init<'_>| Box::new(PickerWidget::default()),
            settings: None,
            overlay_only: true,
        };
        static TYPES: &[&WidgetType] = &[&PICKER_TY];

        let mut host = Host::new(
            crate::inspector::Inspector::new().unwrap(),
            Some(Layout::empty()),
            (1280.0, 720.0),
            1.0,
            Default::default(),
            TYPES,
        );
        host.widgets.insert("explorer".into(), Slot {
            gen: 1,
            ty: &PICKER_TY,
            widget: Box::new(PickerWidget::default()),
            visible: false,
            due: None,
        });
        let mut tx = Tx::default();

        // Enabled: the mounted picker widget takes the request in-shell.
        host.start_file_pick_request("Pick".into(), false, Box::new(|_, _, _| {}), &mut tx);
        assert_eq!(
            host.file_pick.as_ref().map(|p| p.picker_widget.as_str()),
            Some("explorer"),
            "an enabled picker widget must pick in-shell"
        );
        host.cancel_file_pick(&mut tx);
        assert!(host.file_pick.is_none());

        // Disabled: the same widget is skipped, so no in-shell pick starts and the
        // request falls back to the kernel's OS dialog.
        host.menu.disabled_modules = crate::menu::Loaded::Ready(
            HashSet::from(["explorer".to_string()]),
        );
        host.start_file_pick_request("Pick".into(), false, Box::new(|_, _, _| {}), &mut tx);
        assert!(
            host.file_pick.is_none(),
            "a disabled module's widget must not pick files"
        );
    }
}
