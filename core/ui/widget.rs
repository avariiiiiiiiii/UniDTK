//! The widget contract: what a module's native half (`modules/<id>/ui`) implements to live
//! on the desk, and the two handles the shell gives it (`r[shell.widget-contract]`).
//!
//! The shell owns everything every widget shares, once: where the card lands (`desk.rs`), its
//! chrome in both materials, the one surface morph from tile to surface (`surface.rs`), the
//! nesting zone, arrange mode, the hit region, the wake schedule and the kernel link. A widget
//! owns only what is its own: what it draws inside the chrome, how big its surface is, what it
//! shows when nested, the tools it adds in arrange mode, and how it reacts to the kernel's
//! events, a timer, Escape and a press outside.
//!
//! A widget reads through [`View`] (the theme, the time, its tile and box, the morph's
//! progress) and writes through [`Act`] (kernel commands whose answers come back to it, its own
//! record, toasts, its surface). It never holds the shell's state: Rune's handlers are typed on
//! the app state, so [`View::on`] and its siblings bind a handler to the widget by its desk id
//! and find it again when the press arrives. A widget removed meanwhile is simply not found.
//!
//! What a module declares as data lives in its `metadata.json` (`r[modules.metadata]`): the
//! chrome (`"chrome": "bare"` draws no header), the strip radius, `container`, `embeddable`,
//! `singleton`, the tints and the default placement.

use std::any::Any;
use std::sync::Arc;

use rune::el::{Drag, El, PointerEvent};
use rune::{Color, Image, KeyEvent, Pixels, SurfaceFit, TextEdit, Tx};
use serde_json::Value;

pub use crate::arrange::Edge;
pub use crate::desk::{LocalTime, Placement};
pub use crate::motion::{Motion, Token};
pub use crate::surface::Pose as MorphPose;
pub use crate::surface_chrome::{SurfaceRole, SurfaceSpec};
pub use crate::theme::{CardColorMode, Theme};
pub use crate::Host;

/// A module's widget type, registered by the `unidtk-ui` binary.
pub struct WidgetType {
    /// The module id, as in `metadata.json` and the layout's records.
    pub id: &'static str,
    /// Kernel events this type receives (`Widget::on_event`); the link subscribes to the union
    /// of every registered type's events once, at connect.
    pub events: &'static [&'static str],
    pub make: fn(&Init<'_>) -> Box<dyn Widget>,
    /// Optional menu pane, available even when this module has no tile (r[shell.widget-contract]).
    pub settings: Option<crate::settings::Factory>,
    /// True for modules that have no resting desk tile and open solely as a canvas overlay
    /// (for example the file explorer triggered by `explorer-open` / Win+E).
    pub overlay_only: bool,
}

/// A module-agnostic request for an in-shell file or folder picker overlay
/// (`r[modules.no-module-to-module]`, `r[kernel.core-invisible]`, `r[shell.one-morph]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePickRequest {
    pub id: u64,
    pub folder: bool,
    pub title: String,
    pub initial_dir: Option<String>,
}

/// What a new widget is made from.
pub struct Init<'a> {
    /// Its desk id: the module id, or an instance's id.
    pub id: &'a str,
    /// Its record in the layout (`positions[id]`), `Null` when it has none.
    pub record: &'a Value,
}

/// Resting geometry and declared ambient capabilities of another desk widget, in
/// desk-area coordinates (inside `DESK_INSET`). Popups and expanded morphs are excluded.
#[derive(Clone, Debug, PartialEq)]
pub struct Dock {
    pub id: String,
    pub rect: Placement,
    pub capabilities: Vec<&'static str>,
}

/// How big a widget's surface is, in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SurfaceSize {
    /// The whole box (a bare card such as the clock's dashboard).
    Box(f32, f32),
    /// The body under a header card's header: the box is 400 wide and the body's height and
    /// 80 more high, at most 500 (`toggleWidget`).
    Body(f32),
}

/// A widget's surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Surface {
    pub size: SurfaceSize,
    /// Where a bare card's nesting zone starts, in the box's coordinates: `[x, y, width]`. A
    /// header card's zone follows its body.
    pub nest: Option<[f32; 3]>,
}

/// How a surface's box is placed against its tile. `None` (the default) centres the box, as
/// `card::surface_box` does; a dock strip names a side so its panel grows left or right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceAnchor {
    /// The box's left edge stays at the tile's left edge; it grows to the right.
    GrowRight,
    /// The box's right edge stays at the tile's right edge; it grows to the left.
    GrowLeft,
}

pub trait Widget: Any {
    /// Its record changed (a face, a setting); the layout's geometry is the shell's.
    fn sync(&mut self, _record: &Value) {}

    /// Override the card chrome for the selected appearance, when it owns one.
    fn clear_chrome(&self) -> Option<bool> { None }

    /// Override the resting card corner radius (e.g. a circular player disc returns half its side;
    /// `None` uses the theme's `radiusCard` or `radiusStrip`).
    fn card_radius(&self, _theme: &Theme, _tile: Placement) -> Option<f32> { None }

    /// Normalizes a card's resting size `(w, h)` for the desk area `(canvas_w, canvas_h)`.
    /// Widgets with locked geometry (such as the Glyph Bar) return their canonical size so stale
    /// or oversized saves stay tightly wrapped and fit inside the desk; `None` keeps `(w, h)`.
    fn normalize_size(&self, _size: (f32, f32), _canvas: (f32, f32)) -> Option<(f32, f32)> { None }

    /// Custom arrange-mode resize from `start` along `edge` by `delta` (in desk points).
    /// Return `Some(next)` to enforce aspect-locked or custom min/max geometry; `None` falls back
    /// to `arrange::resize`.
    fn resize(&self, _start: Placement, _edge: Edge, _delta: (f32, f32), _symmetric: bool, _canvas: (f32, f32)) -> Option<Placement> { None }

    /// What it draws inside the chrome, in the box's coordinates (`View::frame`). A bare card
    /// draws its tile and its surface alike (the morph clips them); a header card draws the
    /// body under its header, and only while its surface is shown.
    fn content(&self, v: &View<'_>) -> Option<El>;

    /// Its surface, or `None` when it does not open.
    fn surface(&self, _v: &View<'_>) -> Option<Surface> {
        None
    }

    /// How its surface's box is placed against its tile; `None` centres it. A dock strip names a
    /// side so its panel grows left or right instead of around the tile's middle.
    fn surface_anchor(&self) -> Option<SurfaceAnchor> {
        None
    }

    /// Content of an opt-in overlay above the unchanged tile. The shell calls this while
    /// the overlay is opening, open, **and closing**, with `v.frame` at the current window
    /// rectangle and `v.tile` in that rectangle's coordinates. `v.open` becomes false as
    /// soon as close starts: stop accepting changes then, but retain enough state to draw
    /// until `overlay_closed`. Paint the popup's background, border and contents here.
    fn overlay(&self, _v: &View<'_>) -> Option<El> {
        None
    }

    /// The active overlay receives raw vertical wheel travel at `(x, y)` in its own points.
    /// `delta` is in Windows wheel units (+120 is a notch away from the user), not rounded
    /// to notches; `touchpad` identifies the system-direction touchpad stream. Return true
    /// when visible state changed. The shell never sends a wheel to a closing overlay.
    fn overlay_wheel(&mut self, _x: f32, _y: f32, _delta: f32, _touchpad: bool, _act: &mut Act<'_>) -> bool {
        false
    }

    /// The wheel turned `delta` over its open container surface, at `(x, y)` in the surface's own
    /// points. `delta` is raw Windows wheel units (+120 is a notch away from the user), not
    /// rounded to notches; `touchpad` marks the system-direction stream. The shell has already
    /// checked `surface_epoch`. Return true when visible state changed.
    fn surface_wheel(&mut self, _x: f32, _y: f32, _delta: f32, _touchpad: bool, _act: &mut Act<'_>) -> bool {
        false
    }

    /// An overlay's close animation finished; its owner may release its visual snapshot now.
    /// A widget removed from the desk is dropped instead and receives no callback.
    fn overlay_closed(&mut self, _act: &mut Act<'_>) {}

    /// Unclipped decoration drawn above a bare card's chrome in tile coordinates (e.g.
    /// floating title pill, top badge, or audio arcs that extend past the jelly pebble's clip).
    /// Elements that extend outside the tile's box must carry a `card:` or `hit:` key so
    /// `SetWindowRgn` does not clip them (`r[shell.window-region]`).
    fn tile_decor(&self, _v: &View<'_>) -> Option<El> {
        None
    }

    /// Optional unclipped floating popup (such as a right-click context menu) drawn above an
    /// active overlay in canvas coordinates while `v.open` is true. Must carry a `hit:` key so
    /// `SetWindowRgn` covers it outside the overlay frame.
    fn overlay_popup(&self, _v: &View<'_>) -> Option<El> {
        None
    }

    /// Called once when the widget is mounted onto a live kernel link and again after every
    /// WebSocket reconnect, so the widget can bump its connection epoch and refresh state.
    fn on_connected(&mut self, _act: &mut Act<'_>) {}

    /// Called when the kernel event broker reports a sequence gap on an event this widget
    /// subscribes to, so the widget can re-fetch current state.
    fn on_gap(&mut self, _event: &str, _act: &mut Act<'_>) {}

    /// The compact form a host's nesting zone draws, and its height; `None` when it has none
    /// (it cannot be nested).
    fn compact(&self, _v: &View<'_>) -> Option<(El, f32)> {
        None
    }

    /// Controls it adds over its tile in arrange mode, in the tile's coordinates (the clock's
    /// face switcher). Their keys must start with `hit:`.
    fn arrange_tools(&self, _v: &View<'_>) -> Vec<El> {
        Vec::new()
    }

    /// Seconds from now until it has something new to show; `None` sleeps. The shell wakes at
    /// the earliest of every widget's.
    fn wake(&self, _now: &LocalTime) -> Option<f64> {
        None
    }

    /// The wake it asked for came; `true` draws again.
    fn tick(&mut self, _now: &LocalTime, _act: &mut Act<'_>) -> bool {
        false
    }

    /// A kernel event of its type's `events`. `snapshot` marks the catch-up frame a subscribe
    /// or a reconnect replays, which must not repeat a side effect. An event does not draw
    /// the desk again by itself: call [`Act::redraw`] when what the widget shows changed
    /// (`r[shell.redraw-on-change]`).
    fn on_event(&mut self, _name: &str, _payload: &Value, _snapshot: bool, _act: &mut Act<'_>) {}

    /// It came on screen as a surface (its own, or its host's nesting zone) or left it.
    fn shown(&mut self, _visible: bool, _act: &mut Act<'_>) {}

    /// Escape while it is on screen: `true` when it closed something of its own (a list, a
    /// popup), so the surface stays open.
    fn escape(&mut self, _act: &mut Act<'_>) -> bool {
        false
    }

    /// Keyboard input routed while this widget is the open surface/overlay and no focused text
    /// input consumed the key. Return `true` when handled.
    fn key(&mut self, _event: &KeyEvent, _act: &mut Act<'_>) -> bool {
        false
    }

    /// The wheel turned `notches` over its tile (a notch is 120 units; positive is away from the
    /// user, as the page's `deltaY < 0`), while no surface or menu is open. `touchpad` marks
    /// travel that follows the system's scroll direction (natural: fingers down is positive),
    /// which a control that wants the fingers' own direction turns back. `true` when it took it.
    fn wheel(&mut self, _notches: i32, _touchpad: bool, _act: &mut Act<'_>) -> bool {
        false
    }

    /// A press on the bare desk: `true` when it closed something of its own.
    fn outside(&mut self, _act: &mut Act<'_>) -> bool {
        false
    }

    /// Ambient data already shown by this widget on the desk (for example `"time"`, `"date"`,
    /// `"system-volume"`), so ambient/flow widgets avoid duplicating it (`r[modules.no-module-to-module]`).
    fn capabilities(&self) -> &'static [&'static str] {
        &[]
    }

    /// True for ambient/flow widgets drawn below regular cards without a rectangular `card::view`
    /// wrapper, so they can route around docks and emit `card:`/`hit:` regions strictly on their
    /// visible content while empty space stays click-through (`r[shell.window-region]`).
    fn is_ambient(&self) -> bool {
        false
    }

    /// Whether an ambient widget handles vertical wheel travel at window point `(x, y)`
    /// (for example an overflow scroll viewport on a crowded desktop).
    fn ambient_wheel_contains(&self, _x: f32, _y: f32) -> bool {
        false
    }

    /// Whether this widget can serve as the shell's in-app file/folder picker overlay
    /// (`r[modules.no-module-to-module]`, `r[kernel.core-invisible]`).
    fn can_pick_files(&self) -> bool {
        false
    }

    /// Opens this widget in file/folder picker mode for `request`. Returns `true` when accepted.
    fn start_file_pick(&mut self, _request: FilePickRequest, _act: &mut Act<'_>) -> bool {
        false
    }

    /// Cancels an active file/folder pick owned by `request_id` (e.g. Escape / outside click).
    fn cancel_file_pick(&mut self, _request_id: u64, _act: &mut Act<'_>) {}

    /// Optional layout operations committed atomically alongside arrange mode's `"Готово"`
    /// (`desk_apply` with `baseRev`), for widgets that manage their own anchor/scale drafts.
    fn arrange_commit_ops(&self, _area: Placement) -> Option<Vec<Value>> {
        None
    }

    /// Discards any in-progress arrange-mode draft when arrange mode is cancelled or fails to commit.
    fn arrange_cancel(&mut self) {}
}

/// What a widget reads while it draws.
#[derive(Clone, Copy)]
pub struct View<'a> {
    /// Its desk id.
    pub id: &'a str,
    pub theme: &'a Theme,
    /// Monotonic counter bumped whenever the effective `theme` changes, for `rune::memo`.
    pub theme_rev: u64,
    pub motion: &'a Motion,
    pub now: LocalTime,
    pub canvas: (f32, f32),
    /// The widgets' canvas inside the window (`DESK_INSET` on each side).
    pub desk_area: Placement,
    /// Resting geometry and capabilities of all other non-ambient desk cards, in `desk_area` coordinates.
    pub docks: &'a [Dock],
    /// Its tint (`--own-tint`) and the ink readable on it.
    pub tint: Color,
    pub ink: Color,
    /// The box it opens into, on the canvas; everything it draws is in this box's coordinates.
    pub frame: Placement,
    /// Its tile in the box's coordinates.
    pub tile: Placement,
    /// How far its surface is open, 0 (the tile) to 1 (the whole box), as the morph shows it
    /// now: what a part that flies between its tile and its surface follows.
    pub progress: f32,
    /// Its surface is open (or opening).
    pub open: bool,
    pub arranging: bool,
    /// Highlighted by hovering its row in the central menu.
    pub highlighted: bool,
    pub(crate) host: &'a Host,
}

impl<'a> View<'a> {
    /// The same view over another box: what a widget measures its surface in.
    pub fn with_frame(&self, frame: Placement) -> View<'a> {
        View { frame, ..*self }
    }

    /// The theme's accent adapted in OKLCH to stay >= 4.5:1 (WCAG AA) over this widget's own
    /// card surface (`r[theme.contrast]`), for foreground accent text, icons and tinted pills.
    pub fn accent_ink(&self) -> Color {
        self.theme.accent_ink_on(self.theme.surface_wash(self.tint))
    }

    /// A rectangle between `tile` (closed) and `surface` (open) at the morph's progress: a
    /// part that flies from the tile into the surface (`r[motion.shared-flight]`).
    pub fn fly(&self, tile: Placement, surface: Placement) -> Placement {
        let t = self.progress.clamp(0.0, 1.0);
        let lerp = |a: f32, b: f32| a + (b - a) * t;
        Placement { x: lerp(tile.x, surface.x), y: lerp(tile.y, surface.y), w: lerp(tile.w, surface.w), h: lerp(tile.h, surface.h) }
    }

    /// An SVG tinted and rasterized by the image cache, or an empty box of its size until it is.
    pub fn svg(&self, markup: &str, size: f32, colour: Color) -> El {
        crate::shell::svg_icon(self.host, markup, size, colour)
    }

    /// The shell's 64 px noise grain texture and its point dimensions, for Sea Glass popups.
    pub fn grain(&self) -> (&Pixels, (f32, f32)) {
        (&self.host.grain, self.host.grain_size())
    }

    /// Tiles the shell's grain texture across `area` inside a clipped parent (`r[theme.tokens-only]`),
    /// optionally scaled by `opacity` (`1.0` uses the texture's own alpha directly).
    pub fn tile_grain(&self, parent: El, area: (f32, f32), opacity: f32) -> El {
        if self.theme.glass_grain <= 0.0 || opacity <= 0.0 {
            return parent;
        }
        let (grain, grain_size) = self.grain();
        if opacity < 1.0 {
            let layer = crate::card::tile_grain(
                rune::el().absolute(0.0, 0.0).size(area.0, area.1).opacity(opacity),
                grain,
                grain_size,
                (0.0, 0.0),
                area,
            );
            parent.child(layer)
        } else {
            crate::card::tile_grain(parent, grain, grain_size, (0.0, 0.0), area)
        }
    }

    /// The panel surface color at the theme's `surface_opacity` alpha (`r[theme.tokens-only]`).
    pub fn panel_surface_color_alpha(&self) -> Color {
        self.theme.panel_surface_color().alpha(self.theme.surface_opacity)
    }

    /// Wraps `content` in the shared panel chrome: the theme's panel surface color, hairline
    /// border and elevation shadow, through the one surface paint (`r[shell.one-morph]`).
    pub fn surface_panel(&self, container: El, content: El, radius: f32) -> El {
        crate::surface_chrome::wrap_surface(
            container,
            content,
            self.theme,
            &SurfaceSpec::panel(self.theme.panel_surface_color(), radius),
            Some(self.grain()),
        )
    }

    /// Wraps `content` in the panel chrome with a caller-chosen `tint` (an overlay over the desk).
    pub fn surface_overlay(&self, container: El, content: El, tint: Color, radius: f32) -> El {
        crate::surface_chrome::wrap_surface(container, content, self.theme, &SurfaceSpec::panel(tint, radius), Some(self.grain()))
    }

    /// Wraps `content` in the shared floating-popup chrome: an elevated layer over a surface.
    pub fn surface_popup(&self, container: El, content: El, radius: f32) -> El {
        crate::surface_chrome::wrap_surface(
            container,
            content,
            self.theme,
            &SurfaceSpec::popup(self.theme.panel_surface_color(), radius),
            Some(self.grain()),
        )
    }

    /// Wraps `content` in the shared resting-tile chrome with the widget's own `tint`.
    pub fn surface_tile(&self, container: El, content: El, tint: Color, radius: f32) -> El {
        crate::surface_chrome::wrap_surface(container, content, self.theme, &SurfaceSpec::tile(tint, radius), Some(self.grain()))
    }

    /// Paints a nested inset well (a row, bubble or composer inside a glass surface):
    /// translucent, theme-aware, and never a GPU glass slot of its own.
    pub fn surface_inset(&self, element: El, radius: f32) -> El {
        crate::surface_chrome::paint_surface(element, self.theme, &SurfaceSpec::inset(self.theme.panel_surface_color(), radius))
    }

    /// The blurred wallpaper backdrop (`r[shell.backdrop]`) and canvas size, when active.
    pub fn backdrop(&self) -> Option<(&'a Pixels, (f32, f32))> {
        (!self.theme.uses_glass_shader() && self.theme.blur > 0.0 && self.host.backdrop_for.is_some()).then_some((&self.host.backdrop, self.host.canvas))
    }

    /// Loads an image file through Rune's off-thread `ImageCache`, downscaling rasters to the
    /// requested logical size and scale without upscaling, or `None` in headless tests.
    pub fn image_file(&self, path: &str, size_pt: f32) -> Option<Image> {
        self.host.images.as_ref().map(|cache| cache.file_scaled(path, size_pt, self.host.scale))
    }

    /// Loads an image file sized for a logical target box `[width_pt, height_pt]` and `fit`
    /// mode at the host DPI scale without upscaling. Use `SurfaceFit::Fill` for cropped square
    /// or circular covers so wide/tall sources keep full physical pixel density on the short edge.
    pub fn image_file_fit(&self, path: &str, size_pt: [f32; 2], fit: SurfaceFit) -> Option<Image> {
        self.host.images.as_ref().map(|cache| cache.file_resized(path, size_pt, self.host.scale, fit))
    }

    /// Loads encoded image bytes (PNG/JPEG/WebP/etc.) through Rune's content-hashed `ImageCache`.
    pub fn image_load(&self, bytes: Arc<[u8]>) -> Option<Image> {
        self.host.images.as_ref().map(|cache| cache.load(bytes))
    }

    /// Binds a press to this widget: `f` runs on it, if it is still on the desk.
    pub fn on<W: Widget>(&self, f: impl Fn(&mut W, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, act));
        }
    }

    /// Binds a drag to this widget.
    pub fn on_drag<W: Widget>(&self, f: impl Fn(&mut W, &mut Drag, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, &mut Drag, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, drag: &mut Drag, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, drag, act));
        }
    }

    /// Binds a secondary press with local and window coordinates to this widget. Use with
    /// `El::on_secondary_press_local`.
    pub fn on_secondary<W: Widget>(&self, f: impl Fn(&mut W, PointerEvent, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, PointerEvent, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, point: PointerEvent, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, point, act));
        }
    }

    /// Binds pointer motion with local and window coordinates. Use with
    /// `El::on_pointer_move_local`.
    pub fn on_pointer_move<W: Widget>(&self, f: impl Fn(&mut W, PointerEvent, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, PointerEvent, &mut Tx) + 'static {
        self.on_secondary(f)
    }

    /// Binds a layout report (`El::on_layout_tx`) to this widget, with the laid-out rectangle.
    pub fn on_layout<W: Widget>(&self, f: impl Fn(&mut W, [f32; 4], &mut Act<'_>) + 'static) -> impl Fn(&mut Host, [f32; 4], &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, rect: [f32; 4], tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, rect, act));
        }
    }

    /// Binds a drawn-layout report (`El::on_drawn_layout_tx`) to this widget.
    pub fn on_drawn_layout<W: Widget>(&self, f: impl Fn(&mut W, [f32; 4], &mut Act<'_>) + 'static) -> impl Fn(&mut Host, [f32; 4], &mut Tx) + 'static {
        self.on_layout(f)
    }

    /// A local morph owned by this widget (`Act::open_popup` / `Act::open_transition`):
    /// its box and pose while it exists (including while it is closing).
    pub fn morph(&self, key: &str) -> Option<(Placement, MorphPose)> {
        let local = self.host.local_morph(self.id, key)?;
        let pose = local.morph.pose(std::time::Instant::now());
        if pose.done && !pose.open {
            return None;
        }
        Some((local.morph.frame, pose))
    }

    /// Whether this widget's local morph `key` exists (open or closing).
    pub fn morph_alive(&self, key: &str) -> bool {
        self.host.local_morph(self.id, key).is_some_and(|local| {
            local.morph.is_open() || !local.morph.pose(std::time::Instant::now()).done
        })
    }

    /// Binds enter/leave to this widget. Use with `El::on_hover_change`.
    pub fn on_hover_change<W: Widget>(&self, f: impl Fn(&mut W, bool, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, bool, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, inside: bool, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, inside, act));
        }
    }

    /// Binds focus loss of a text field (`El::on_focus_lost`) to this widget.
    pub fn on_focus_lost<W: Widget>(&self, f: impl Fn(&mut W, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, act));
        }
    }

    /// Binds a text field's key interceptor (`El::on_input_key`) to this widget.
    pub fn on_input_key<W: Widget>(&self, f: impl Fn(&mut W, &KeyEvent, &mut Act<'_>) -> bool + 'static) -> impl Fn(&mut Host, &KeyEvent, &mut Tx) -> bool + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, event: &KeyEvent, tx: &mut Tx| {
            let mut handled = false;
            host.with_widget::<W>(&id, tx, |widget, act| handled = f(widget, event, act));
            handled
        }
    }

    /// Binds a text field's change callback (`El::on_input_change`) to this widget.
    pub fn on_input_change<W: Widget>(&self, f: impl Fn(&mut W, &str, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, &str, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, value: &str, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, value, act));
        }
    }

    /// A text field's state inside this widget, for `text_input(..).on_edit(..)`. A widget
    /// gone meanwhile edits a scratch field nobody reads.
    pub fn edit<W: Widget>(&self, field: fn(&mut W) -> &mut TextEdit) -> impl Fn(&mut Host) -> &mut TextEdit + 'static {
        let id = self.id.to_string();
        move |host: &mut Host| host.widget_field::<W>(&id, field)
    }

    /// Binds a text link press (`El::on_link`) to this widget.
    pub fn on_link<W: Widget>(&self, f: impl Fn(&mut W, &str, &mut Act<'_>) + 'static) -> impl Fn(&mut Host, &str, &mut Tx) + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, url: &str, tx: &mut Tx| {
            host.with_widget::<W>(&id, tx, |widget, act| f(widget, url, act));
        }
    }

    /// Binds a wheel event (`El::on_wheel`) to this widget; returning `true` consumes the scroll.
    pub fn on_wheel<W: Widget>(
        &self,
        f: impl Fn(&mut W, rune::WheelEvent, &mut Act<'_>) -> bool + 'static,
    ) -> impl Fn(&mut Host, rune::WheelEvent, &mut Tx) -> bool + 'static {
        let id = self.id.to_string();
        move |host: &mut Host, event: rune::WheelEvent, tx: &mut Tx| {
            let mut handled = false;
            host.with_widget::<W>(&id, tx, |widget, act| handled = f(widget, event, act));
            handled
        }
    }

    /// An element that swallows presses, so a press on a widget's own controls does not reach
    /// the card under them (`stopPropagation`).
    pub fn swallow(&self, element: El) -> El {
        element.on_press(|_: &mut Host| {})
    }
}

/// A widget's write path. Everything it asks for is applied by the shell after the handler
/// returns, so the widget never holds the shell's state.
pub struct Act<'t> {
    pub(crate) id: String,
    pub(crate) ops: Vec<Op>,
    /// Granted only by the live shell when dispatching a visible widget's tick.
    pub(crate) visibility: Option<(isize, Placement)>,
    pub tx: &'t mut Tx,
}

pub(crate) type Reply = Box<dyn FnOnce(&mut dyn Widget, Result<Value, String>, &mut Act<'_>) + Send>;
pub(crate) type FilePickReply = Box<dyn FnOnce(&mut dyn Widget, Result<Option<String>, String>, &mut Act<'_>) + Send>;

/// The kind of a widget-owned local morph: a fading standalone popup, an opaque pane
/// transition whose origin is projected into the target, or an opaque unfold that starts at
/// the trigger's exact rectangle even outside the target (`r[motion.clip-morph]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalMorphKind {
    Popup,
    View,
    Unfold,
}

pub(crate) enum Op {
    Call { cmd: String, args: Value, reply: Option<Reply>, timeout: std::time::Duration },
    PickFile { title: String, folder: bool, reply: FilePickReply },
    CompleteFilePick { id: u64, chosen: Option<String> },
    Save(Value),
    Toast { text: String, error: bool },
    Log(String),
    Open,
    OpenOverlay { origin: Placement, radius: f32, size: (f32, f32) },
    OpenCanvasOverlay { size: (f32, f32) },
    OpenLocalMorph { key: String, target: Placement, origin: Placement, origin_radius: f32, target_radius: f32, kind: LocalMorphKind },
    CloseLocalMorph { key: String },
    ResizeOverlay { size: (f32, f32) },
    Close,
    Hide,
    Redraw,
}

impl<'t> Act<'t> {
    pub(crate) fn new(id: &str, tx: &'t mut Tx) -> Act<'t> {
        Act { id: id.to_string(), ops: Vec::new(), visibility: None, tx }
    }

    /// Whether a visibility-dependent side effect may be reported now. Denied
    /// outside a live foreground tick, e.g. preview, probe and covered/locked
    /// desktop. This does not say which rows are visible; the widget measures
    /// them and must obtain this guard again immediately before reporting.
    pub fn can_report_visibility(&self) -> bool {
        self.visibility.is_some_and(|(hwnd, frame)| crate::desktop_host::can_report_visibility(hwnd, frame))
    }

    /// Its desk id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// A kernel command; `then` runs on this widget with the answer, if it is still the same
    /// widget on the desk when the answer comes.
    pub fn call<W: Widget>(&mut self, cmd: &str, args: Value, then: impl FnOnce(&mut W, Result<Value, String>, &mut Act<'_>) + Send + 'static) {
        self.call_within(cmd, args, crate::ws_client::REPLY_TIMEOUT, then);
    }

    /// [`Act::call`] for a command that runs for seconds (`long` in its module's contract,
    /// `r[ipc.long-commands-off-thread]`): its answer is waited for `timeout`.
    pub fn call_within<W: Widget>(&mut self, cmd: &str, args: Value, timeout: std::time::Duration, then: impl FnOnce(&mut W, Result<Value, String>, &mut Act<'_>) + Send + 'static) {
        let reply: Reply = Box::new(move |widget: &mut dyn Widget, result, act| {
            let any: &mut dyn Any = widget;
            if let Some(widget) = any.downcast_mut::<W>() {
                then(widget, result, act);
            }
        });
        self.ops.push(Op::Call { cmd: cmd.to_string(), args, reply: Some(reply), timeout });
    }

    /// A kernel command whose answer nobody waits for; a failure is logged.
    pub fn send(&mut self, cmd: &str, args: Value) {
        self.ops.push(Op::Call { cmd: cmd.to_string(), args, reply: None, timeout: crate::ws_client::REPLY_TIMEOUT });
    }

    /// Picks a local file or folder through the shell's in-app picker widget (falling back to
    /// the OS dialog only when no picker widget is mounted). Keeps the calling widget's surface
    /// open behind the picker (`r[shell.one-morph]`, `r[motion.lifo-stack]`).
    pub fn pick_file<W: Widget>(
        &mut self,
        title: impl Into<String>,
        folder: bool,
        then: impl FnOnce(&mut W, Result<Option<String>, String>, &mut Act<'_>) + Send + 'static,
    ) {
        let reply: FilePickReply = Box::new(move |widget: &mut dyn Widget, result, act| {
            let any: &mut dyn Any = widget;
            if let Some(widget) = any.downcast_mut::<W>() {
                then(widget, result, act);
            }
        });
        self.ops.push(Op::PickFile {
            title: title.into(),
            folder,
            reply,
        });
    }

    /// Completes (with `Some(path)`) or cancels (`None`) an active [`FilePickRequest`].
    pub fn complete_file_pick(&mut self, id: u64, chosen: Option<String>) {
        self.ops.push(Op::CompleteFilePick { id, chosen });
    }

    /// Merges `fields` into its own record through `desk_apply` (a face, a setting).
    pub fn save(&mut self, fields: Value) {
        self.ops.push(Op::Save(fields));
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.ops.push(Op::Toast { text: text.into(), error: false });
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.ops.push(Op::Toast { text: text.into(), error: true });
    }

    /// A line in the kernel's log under the frontend source.
    pub fn log(&mut self, text: impl Into<String>) {
        self.ops.push(Op::Log(text.into()));
    }

    /// Opens its surface (another open one folds first).
    pub fn open(&mut self) {
        self.ops.push(Op::Open);
    }

    /// Opens a separate, centered popup over the unchanged tile. `origin` is the pressed
    /// rectangle in tile-local points; its radius is `origin_radius`. Invalid or empty
    /// geometry is ignored. The popup uses the theme's surface radius and `motion` token.
    pub fn open_overlay(&mut self, origin: Placement, origin_radius: f32, size: (f32, f32)) {
        self.ops.push(Op::OpenOverlay { origin, radius: origin_radius, size });
    }

    /// Opens a canvas-centered overlay for an `overlay_only` module (or any widget) clamped to
    /// the desk canvas with standard margins, animated through the single canonical morph.
    pub fn open_canvas_overlay(&mut self, size: (f32, f32)) {
        self.ops.push(Op::OpenCanvasOverlay { size });
    }

    /// Opens (or reopens from its live pose) an inner popup (`key`) from `origin` into
    /// `target`, in this widget's own drawing coordinates. The shell steps the canonical
    /// `surface::Morph` clip/opacity, wakes frames and drops the popup when its close ends;
    /// the widget reads its pose with `View::morph(key)` and clips the content itself.
    /// Repeating the call with a new `target` retargets without a jump.
    pub fn open_popup(&mut self, key: &str, target: Placement, origin: Placement, origin_radius: f32, target_radius: f32) {
        self.ops.push(Op::OpenLocalMorph {
            key: key.to_string(), target, origin, origin_radius, target_radius, kind: LocalMorphKind::Popup,
        });
    }

    /// Opens an inner view transition (`key`) from `origin` into `target`: the same clip
    /// morph without the popup fade, for switching panes inside a widget (Telegram chats,
    /// topics, settings, auth, back).
    pub fn open_transition(&mut self, key: &str, target: Placement, origin: Placement, origin_radius: f32, target_radius: f32) {
        self.ops.push(Op::OpenLocalMorph {
            key: key.to_string(), target, origin, origin_radius, target_radius, kind: LocalMorphKind::View,
        });
    }

    /// Opens an inner pane transition (`key`) that unfolds from the trigger's **exact**
    /// rectangle into `target`, with no projection of the origin onto the target's edges:
    /// a sidebar row, tab pill or folder tile that lies outside the pane starts the clip at
    /// its own drawn rect, and the previous pane stays visible underneath until covered
    /// (`r[motion.clip-morph]`, `r[motion.reversal]`). The widget keeps drawing the previous
    /// content under the clip while `View::morph(key)` is running.
    pub fn open_unfold(&mut self, key: &str, target: Placement, origin: Placement, origin_radius: f32, target_radius: f32) {
        self.ops.push(Op::OpenLocalMorph {
            key: key.to_string(), target, origin, origin_radius, target_radius, kind: LocalMorphKind::Unfold,
        });
    }

    /// Starts folding inner morph `key` back into its origin. The morph stays alive until the
    /// close finishes (its pose keeps drawing the clipped surface inert).
    pub fn close_popup(&mut self, key: &str) {
        self.ops.push(Op::CloseLocalMorph { key: key.to_string() });
    }

    /// Retargets this widget's open overlay to `size`, centered on the unchanged tile.
    /// The current frame is sampled first; an interrupted resize does not jump.
    pub fn resize_overlay(&mut self, size: (f32, f32)) {
        self.ops.push(Op::ResizeOverlay { size });
    }

    /// Folds its surface.
    pub fn close(&mut self) {
        self.ops.push(Op::Close);
    }

    /// Takes this widget off the desk (`hide` for a base module, `remove_instance` for an instance).
    pub fn hide(&mut self) {
        self.ops.push(Op::Hide);
    }

    /// Draw again: what it shows changed. A kernel event draws nothing without it.
    pub fn redraw(&mut self) {
        self.ops.push(Op::Redraw);
    }
}

/// Whether the machine is online now (`navigator.onLine`).
pub fn online() -> bool {
    crate::desktop_host::is_online()
}
