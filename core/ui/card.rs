//! One card on the desk, for every widget alike (`buildWidgetCard`, `.widget-card` in
//! `styles.css`): its chrome in both materials, the clip the surface morph shows
//! (`surface.rs`), the jelly wash and grain, the header of a header card with its icon flying
//! into the surface (`r[motion.shared-flight]`), the body or the bare content the widget draws,
//! the nesting zone, the outlines, and arrange mode's chrome. `r[theme.tokens-only]`.

use rune::el::{col, el, row, text, El};
use rune::{Color, Pixels, Shadow, TextStyle, Tx};

use crate::desk::Placement;
use crate::surface::Pose;
use crate::theme::{derived, scaled, Theme};
use crate::widget::SurfaceAnchor;
use crate::Host;

/// `.widget-card` without a stored size: 340 wide, the 64 px header high.
pub const CARD: (f32, f32) = (340.0, 64.0);
/// `toggleWidget`: a header card opens 400 wide and at most 500 high.
pub const OPEN_WIDTH: f32 = 400.0;
pub const OPEN_MAX: f32 = 500.0;
/// The body inside an opened header card: the 1 px border and 16 px each side, under the
/// 64 px header and the body's 2 px.
pub const BODY_X: f32 = 17.0;
pub const BODY_Y: f32 = 67.0;
pub const BODY_W: f32 = OPEN_WIDTH - 2.0 - 32.0;

fn shadow(x: f32, y: f32, blur: f32, spread: f32, color: Color, inset: bool) -> Shadow {
    Shadow { x, y, blur, spread, color, inset }
}

/// The card's resting radius: the strip radius for a strip card (the page's
/// `.telegram-widget:not(.expanded)`, `.glyph-bar-widget`, which only Sea Glass wears; Nothing
/// Classic wears it here too, so the slider shows in both), the card radius otherwise.
pub fn tile_radius(theme: &Theme, strip: bool) -> f32 {
    if strip { theme.radius_strip } else { theme.radius_card }
}

/// The surface radius a card opens to (`.widget-card.expanded`).
pub fn surface_radius(theme: &Theme) -> f32 {
    theme.radius_surface
}

/// The card's own unified optical paint (body, bevel, border, shadows) driven purely by the
/// elementary v5 theme tokens. `editing` is arrange mode: ensures at least a 14 % border so
/// every tile stays visible while dragging.
pub fn paint(card: El, theme: &Theme, tint: Color, radius: f32, expanded: bool, editing: bool) -> El {
    if theme.uses_glass_shader() {
        // A shader theme paints no opaque fill here: the sibling GPU lens `view` mounts from
        // the same spec paints the refracted body, so this keeps only the radius, the crisp
        // hairline border and the soft outer shadow (`r[theme.tokens-only]`, `r[shell.one-morph]`).
        let spec = if expanded {
            crate::surface_chrome::SurfaceSpec::surface(tint, radius).with_editing(editing)
        } else {
            crate::surface_chrome::SurfaceSpec::tile(tint, radius).with_editing(editing)
        };
        return crate::surface_chrome::paint_surface(card, theme, &spec);
    }
    let hi = Color::WHITE;
    let base = theme.card_fill_color(tint);
    if expanded {
        // Expanded card keeps its dock body under the wash layer (`view` fades the surface wash
        // over it), takes the surface radius and a hairline border, and drops its resting shadow.
        let mut card = card.radius(radius).fill(Color { a: theme.glass_opacity, ..base });
        if theme.glass_depth > 0.0 {
            card = card.linear_gradient(
                155f32.to_radians(),
                [(0.42, hi.alpha(0.0)), (1.0, derived(base, -0.07, 1.5, 0.02, theme.glass_depth * 0.75))],
            );
        }
        let border_col = theme.bg_elevated.alpha(theme.border_opacity.max(0.16));
        return card.border(1.0, border_col);
    }

    let mut card = card.radius(radius).fill(Color { a: theme.glass_opacity, ..base });
    if theme.border_opacity > 0.0 || editing {
        let motion = theme.motion();
        let ease = motion.tween(motion.duration(crate::motion::Token::Transient), crate::motion::STANDARD);
        let alpha = if editing { theme.border_opacity.max(0.14) } else { theme.border_opacity };
        card = card
            .border(1.0, theme.bg_elevated.alpha(alpha))
            .token_motion(rune::Spring::new(motion.duration(crate::motion::Token::Transient), 0.0))
            .hover_border(Color::TRANSPARENT)
            .hover_motion(ease, ease);
    }
    if theme.glass_depth > 0.0 {
        card = card
            .linear_gradient(
                155f32.to_radians(),
                [(0.42, hi.alpha(0.0)), (1.0, derived(base, -0.07, 1.5, 0.02, theme.glass_depth * 0.75))],
            )
            .box_shadow(shadow(-2.0, -3.0, 6.0, 0.0, derived(base, -0.2, 1.4, 0.0, theme.glass_depth * 0.45), true));
    }
    if theme.glass_rim > 0.0 {
        card = card
            .box_shadow(shadow(0.0, 1.5, 0.0, 0.0, hi.alpha(theme.glass_rim * 0.9), true))
            .box_shadow(shadow(1.5, 0.0, 0.0, 0.0, hi.alpha(theme.glass_rim * 0.35), true));
    }
    if theme.glass_shadow > 0.0 {
        let offset = theme.shadow_offset;
        card = card
            .box_shadow(shadow(
                offset * 0.6,
                offset,
                offset * 1.6,
                -offset * 0.2,
                scaled(base, 0.5, 0.5, 0.0, theme.glass_shadow * 0.6),
                false,
            ))
            .box_shadow(shadow(1.0, 2.0, 3.0, 0.0, theme.scrim.alpha(theme.glass_shadow * 0.2), false));
    }
    card
}

fn style(theme: &Theme, size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).family(Theme::family(theme.font_body)).lh_normal()
}

fn display_style(theme: &Theme, size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).family(Theme::family(theme.font_display)).lh_normal()
}

/// A header card's header (`.widget-header`): 13 x 16 padding, the 38 px icon, the name and
/// description, the chevron that turns a quarter when open. A tile at most 150 px wide shows
/// its icon alone, centred. `icon` false leaves the icon's place empty (it is flying).
#[derive(Clone, Copy)]
pub struct Header<'a> {
    pub name: &'a str,
    pub desc: &'a str,
    pub icon: &'a str,
    pub ink: Color,
    pub width: f32,
    pub expanded: bool,
}

/// Where the header's icon sits in a header `width` wide.
pub fn header_icon_at(width: f32, expanded: bool) -> (f32, f32) {
    if width <= 150.0 && !expanded { ((width - 38.0) / 2.0, 13.0) } else { (16.0, 13.0) }
}

fn header_icon(host: &Host, theme: &Theme, icon: &str, ink: Color) -> El {
    col().size(38.0, 38.0).radius(11.0).items_center().justify_center()
        .fill(theme.bg_elevated.alpha(0.06)).border(1.0, theme.bg_elevated.alpha(0.06))
        .child(crate::shell::svg_icon(host, icon, 20.0, ink.alpha(0.7)))
}

fn header(host: &Host, theme: &Theme, h: &Header<'_>, show_icon: bool, clip_radius: Option<f32>) -> El {
    let motion = theme.motion();
    let compact = h.width <= 150.0 && !h.expanded;
    let icon = if show_icon { header_icon(host, theme, h.icon, h.ink) } else { el().size(38.0, 38.0) };
    // `.widget-header:hover` washes it 3 %; `:active` 6 %.
    let mut head = row().w(h.width).h(64.0).gap(12.0).items_center()
        .hover(theme.bg_elevated.alpha(0.03)).press(theme.bg_elevated.alpha(0.06))
        .hover_motion(motion.tween(motion.duration(crate::motion::Token::Hover), crate::motion::STANDARD), motion.tween(motion.duration(crate::motion::Token::Hover), crate::motion::STANDARD))
        .child(icon);
    if let Some(r) = clip_radius {
        head = head.radius(r);
    }
    if compact {
        return head.justify_center();
    }
    let chevron = [([9.0, 18.0], [15.0, 12.0]), ([15.0, 12.0], [9.0, 6.0])];
    // `transition: transform var(--dur-layout) var(--ease-spring)`.
    let turn = motion.tween(motion.duration(crate::motion::Token::Layout), crate::motion::SPRING);
    head = head.px(16.0)
        .child(
            col().grow(1.0).min_w(0.0)
                .child(text(h.name.to_string()).font(display_style(theme, 13.76, 500.0)).color(h.ink).single_line().truncate())
                .child(text(h.desc.to_string()).font(style(theme, 11.2, 400.0)).color(h.ink.alpha(0.62)).single_line().truncate().mt(1.0)),
        )
        .child(
            el().size(16.0, 16.0)
                .shape(crate::controls::glyph(&chevron, h.ink.alpha(if h.expanded { 0.68 } else { 0.48 }), 2.5))
                .rotate(if h.expanded { std::f32::consts::FRAC_PI_2 } else { 0.0 })
                .rotate_motion(turn),
        );
    head
}

/// Everything one card needs to be drawn.
pub struct Frame<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub theme: &'a Theme,
    pub tint: Color,
    pub strip: bool,
    /// Optional widget-owned resting corner radius (e.g. circular disc player = `side / 2`).
    pub radius_override: Option<f32>,
    /// The card paints nothing of its own (`"flatChrome": "none"` under the flat material).
    pub clear: bool,
    /// The tile on the canvas, and the box it opens into.
    pub tile: Placement,
    pub frame: Placement,
    /// The morph's pose while its surface is open or folding; `None` at rest on the desk.
    pub pose: Option<Pose>,
    pub grain: &'a Pixels,
    pub grain_size: (f32, f32),
    /// A header card's header; `None` for a bare card.
    pub header: Option<Header<'a>>,
    /// What the widget draws, in the box's coordinates (a header card's body is placed under
    /// the header by the caller).
    pub content: Option<El>,
    /// The nesting zone and where it starts, in the box's coordinates.
    pub nest: Option<(El, [f32; 3])>,
    /// The outline it wears (the menu's highlight, a nesting mark) and its offset.
    pub outline: Option<(Color, f32)>,
    /// Drawn over the tile in its coordinates: arrange mode's handles, "×" and the widget's
    /// tools.
    pub overlay: Vec<El>,
    /// Arrange mode is dragging this card (`.widget-card.dragging`).
    pub dragged: bool,
    /// Arrange mode is on.
    pub editing: bool,
    /// The blurred wallpaper a flat card shows under its glass, and the canvas it covers.
    pub backdrop: Option<(&'a Pixels, (f32, f32))>,
    /// Wires the card's own element: its press, its drag, a file drop.
    pub window: Box<dyn FnOnce(El) -> El + 'a>,
    /// Wires a header card's header: a folder opens from it.
    pub head: Box<dyn FnOnce(El) -> El + 'a>,
}

fn tile_grain_rects((ox, oy): (f32, f32), (gw, gh): (f32, f32), area: (f32, f32)) -> Vec<(f32, f32, f32, f32)> {
    let mut rects = Vec::new();
    if gw <= 0.0 || gh <= 0.0 || area.0 <= 0.0 || area.1 <= 0.0 {
        return rects;
    }
    let mut gy = 0.0;
    while gy < area.1 {
        let th = (area.1 - gy).min(gh);
        let mut gx = 0.0;
        while gx < area.0 {
            let tw = (area.0 - gx).min(gw);
            if tw > 0.0 && th > 0.0 {
                rects.push((ox + gx, oy + gy, tw, th));
            }
            gx += gw;
        }
        gy += gh;
    }
    rects
}

/// Tiles the shell's 64-pt-aligned grain image across `area` starting at `(ox, oy)` inside a clipped parent,
/// clamping edge tiles to `area` so grain never bleeds past the card bounds.
pub(crate) fn tile_grain(mut parent: El, grain: &Pixels, grain_size: (f32, f32), origin: (f32, f32), area: (f32, f32)) -> El {
    for (x, y, tw, th) in tile_grain_rects(origin, grain_size, area) {
        parent = parent.child(el().absolute(x, y).size(tw, th).pixels(grain));
    }
    parent
}

/// Whether `inside` of a card requires `clip_rounded(radius)` (an isolated `Rgba16Float` layer).
/// Static closed non-strip cards with no sheen/grain (folders and padded bare cards in
/// `nothing-dark`) paint directly into the card pass without allocating a per-card layer target;
/// `open`, `strip` (Telegram), and `Sea Glass` (`sheen`/`grain`) keep it.
fn inside_needs_clip_rounded(clear: bool, open: bool, strip: bool, theme: &Theme) -> bool {
    !clear && (open || strip || theme.glass_grain > 0.0 || theme.glass_sheen > 0.0)
}

/// The card: an element the size of its box at the box's place, holding the visible window.
pub fn view(host: &Host, f: Frame<'_>) -> El {
    let theme = f.theme;
    let open = f.pose.is_some();
    let tile_in_box = Placement { x: f.tile.x - f.frame.x, y: f.tile.y - f.frame.y, w: f.tile.w, h: f.tile.h };
    let (window, radius) = match f.pose {
        Some(pose) => (pose.clip.window(f.frame), pose.clip.radius),
        None => (tile_in_box, f.radius_override.unwrap_or_else(|| tile_radius(theme, f.strip))),
    };
    let progress = f.pose.map_or(0.0, |p| p.progress);
    let shift = |element: El, x: f32, y: f32| element.absolute(x - window.x, y - window.y);

    // Inside the clip: the jelly sheen, wash and grain, the content, the header, the zone.
    let mut inside = el().absolute(0.0, 0.0).size(window.w, window.h);
    // `overflow: visible` on a card that paints nothing: the LEDs' glow is not cut at its edge.
    let clip_inside = inside_needs_clip_rounded(f.clear, open, f.strip, theme);
    if clip_inside {
        inside = inside.clip_rounded(radius);
    }
    let painted_box = if open { (f.frame.w, f.frame.h) } else { (window.w, window.h) };
    let origin = if open { (0.0, 0.0) } else { (window.x, window.y) };
    if !f.clear {
        let hi = Color::WHITE;
        if theme.glass_sheen > 0.0 {
            inside = inside.child(
                shift(el().size(painted_box.0, painted_box.1), origin.0, origin.1)
                    .radial_gradient([0.18, 0.08], [1.2 * painted_box.0, 0.95 * painted_box.1], [(0.0, hi.alpha(theme.glass_sheen * 0.7)), (0.58, hi.alpha(0.0))]),
            );
        }
        if let Some(pose) = f.pose {
            // Expanded surface wash (`::after` under the grain): smoothly fades from dock body
            // to the surface color (optionally tinted by `surface_tint`), its alpha the theme's
            // `surfaceOpacity` token. A shader theme skips the opaque fill entirely — the
            // sibling GPU lens interpolates `tint_opacity` and `blur_pt` smoothly from
            // `pose.wash` / `pose.progress` (`r[theme.tokens-only]`, `r[shell.one-morph]`).
            if !theme.uses_glass_shader() {
                let wash_alpha = theme.surface_opacity;
                let mut wash = shift(el().size(f.frame.w, f.frame.h), 0.0, 0.0)
                    .fill(theme.surface_wash(f.tint).alpha(wash_alpha))
                    .opacity(pose.wash);
                if theme.glass_sheen > 0.0 {
                    wash = wash.radial_gradient([0.15, 0.0], [1.2 * f.frame.w, 0.7 * f.frame.h], [(0.0, hi.alpha(theme.glass_sheen * 0.55)), (0.6, hi.alpha(0.0))]);
                }
                if theme.glass_rim > 0.0 {
                    wash = wash.child(el().absolute(0.0, 0.0).w(f.frame.w).h(1.5).fill(hi.alpha(theme.glass_rim * 0.9)));
                }
                inside = inside.child(wash);
            }
        }
        if theme.glass_grain > 0.0 {
            inside = tile_grain(inside, f.grain, f.grain_size, (-window.x, -window.y), (f.frame.w, f.frame.h));
        }
    }
    if let Some(content) = f.content {
        inside = inside.child(shift(el().size(f.frame.w, f.frame.h), 0.0, 0.0).child(content));
    }
    let mut flying_icon = None;
    let wire_head = f.head;
    if let Some(h) = &f.header {
        if open {
            // The card is laid out at its box from the first frame: the header sits at the
            // box's top, and only its icon flies from the tile into it.
            inside = inside.child(wire_head(shift(el(), 0.0, 0.0).child(header(host, theme, &Header { width: f.frame.w, ..*h }, false, None))));
            let from = header_icon_at(f.tile.w, false);
            let to = header_icon_at(f.frame.w, true);
            let at = (tile_in_box.x + from.0 + (to.0 - (tile_in_box.x + from.0)) * progress, tile_in_box.y + from.1 + (to.1 - (tile_in_box.y + from.1)) * progress);
            flying_icon = Some(shift(header_icon(host, theme, h.icon, h.ink), at.0, at.1));
        } else {
            inside = inside.child(wire_head(el().child(header(host, theme, &Header { width: window.w, ..*h }, true, (!clip_inside).then_some(radius)))));
        }
    }
    if let Some(icon) = flying_icon {
        inside = inside.child(icon);
    }
    if let Some((zone, [x, y, w])) = f.nest {
        inside = inside.child(shift(el().w(w), x, y).child(zone));
    }

    let mut card = if open {
        // The painted box under the clip; its shadows are gone while expanded.
        el().key(format!("card:{}", f.id)).label(f.label.to_string())
            .absolute(window.x, window.y).size(window.w, window.h).clip_rounded(radius)
            .child(shift(paint(el().size(f.frame.w, f.frame.h), theme, f.tint, surface_radius(theme), true, f.editing), 0.0, 0.0))
            .child(inside)
    } else {
        let body = el().key(format!("card:{}", f.id)).label(f.label.to_string()).absolute(window.x, window.y).size(window.w, window.h);
        // Transparent bare widgets (e.g. classic Glyph Bar LEDs): no chrome at rest,
        // but keep a clear dashed frame in arrange mode so the bounds stay visible while moving/resizing.
        if f.clear {
            let body = if f.editing {
                body.radius(radius)
                    .fill(theme.scrim.alpha(0.12))
                    .border(1.0, theme.accent.alpha(0.75))
                    .border_dash(3.0, 3.0)
            } else {
                body
            };
            body.child(inside)
        } else {
            paint(body, theme, f.tint, radius, false, f.editing).child(inside)
        }
    };
    card = (f.window)(card);
    if f.dragged {
        // `.widget-card.dragging`: lifted, 88 %, a deeper shadow.
        card = card.opacity(0.88).shadow(24.0, 60.0, Color::BLACK.alpha(0.35));
    }
    if let Some((colour, offset)) = f.outline {
        card = card.outline(2.0, offset, colour);
    }
    for part in f.overlay {
        card = card.child(part);
    }
    // The card's whole box, keyed by its id: Rune knows a card by its key, not by its place
    // among the desk's children, which changes as a card opens over the others or arrange
    // mode adds its grid; an unkeyed wrapper would be taken for its neighbour and fly there.
    // Its rect is what takes the pointer (`widget:` in the window region).
    let mut out = el().key(format!("widget:{}", f.id)).absolute(f.frame.x, f.frame.y).size(f.frame.w, f.frame.h);
    // An expanded opaque surface sits over its own wash rather than blurring the wallpaper;
    // a shader theme skips the static backdrop entirely — its GPU lens refracts the live
    // scene itself (`r[theme.tokens-only]`).
    if let Some((backdrop, canvas)) = f.backdrop.filter(|_| !theme.uses_glass_shader() && !(open && theme.surface_opacity >= 0.99) && !f.clear) {
        // `backdrop-filter`: the wallpaper under the card, blurred, under its translucent fill.
        out = out.child(
            el().absolute(window.x, window.y).size(window.w, window.h).clip_rounded(radius)
                .child(el().absolute(-(f.frame.x + window.x), -(f.frame.y + window.y)).size(canvas.0, canvas.1).pixels(backdrop)),
        );
    }
    // A shader theme's GPU lens: a direct sibling inside `out` right before `card`, outside
    // the card's `clip_rounded`, so `El::effect` is never isolated in an offscreen layer and
    // refracts the live UI + wallpaper seamlessly through the entire open/close morph
    // (`r[shell.one-morph]`, `r[motion.clip-morph]`).
    if theme.uses_glass_shader() && !f.clear {
        let spec = match f.pose {
            Some(pose) => crate::surface_chrome::SurfaceSpec::surface(f.tint, radius)
                .with_morph(pose.wash, pose.progress)
                .with_editing(f.editing),
            None => crate::surface_chrome::SurfaceSpec::tile(f.tint, radius).with_editing(f.editing),
        };
        if let Some(layer) = crate::surface_chrome::glass_effect_layer(theme, &spec) {
            let layer = layer.absolute(window.x, window.y).size(window.w, window.h);
            out = out.child(if f.dragged { layer.opacity(0.88) } else { layer });
        }
    }
    out.child(card)
}

/// `toggleWidget`'s box: `size` centred on the tile, pushed inside the window with a 10 px
/// margin, and never so far that the tile would fall outside it.
pub fn surface_box(tile: Placement, (w, h): (f32, f32), canvas: (f32, f32)) -> Placement {
    let margin = 10.0;
    let mut cx = tile.x + tile.w / 2.0;
    let mut cy = tile.y + tile.h / 2.0;
    if cx - w / 2.0 < margin {
        cx += margin - (cx - w / 2.0);
    } else if cx + w / 2.0 > canvas.0 - margin {
        cx -= cx + w / 2.0 - (canvas.0 - margin);
    }
    if cy - h / 2.0 < margin {
        cy += margin - (cy - h / 2.0);
    } else if cy + h / 2.0 > canvas.1 - margin {
        cy -= cy + h / 2.0 - (canvas.1 - margin);
    }
    let x = (tile.x + tile.w - w).max((cx - w / 2.0).min(tile.x));
    let y = (tile.y + tile.h - h).max((cy - h / 2.0).min(tile.y));
    Placement { x, y, w, h }
}

/// A sideways box: the tile's edge the anchor names stays at the box's edge, so the panel grows
/// left or right from its strip. The box is top-aligned with the tile and clamped inside the
/// window with the same 10 px margin; the tile is not forced inside the box (a strip at the very
/// edge keeps its place and the box starts at the margin).
pub fn surface_box_sideways(tile: Placement, (w, h): (f32, f32), canvas: (f32, f32), anchor: SurfaceAnchor) -> Placement {
    let margin = 10.0;
    let x = match anchor {
        SurfaceAnchor::GrowRight => tile.x,
        SurfaceAnchor::GrowLeft => tile.x + tile.w - w,
    };
    let y = tile.y;
    let x = x.clamp(margin, (canvas.0 - margin - w).max(margin));
    let y = y.clamp(margin, (canvas.1 - margin - h).max(margin));
    Placement { x, y, w, h }
}

/// A press handler that toggles card `id`.
pub fn toggle(id: &str) -> impl Fn(&mut Host, &mut Tx) + 'static {
    let id = id.to_string();
    move |host: &mut Host, tx: &mut Tx| host.toggle_card(&id, tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_box_grows_round_the_tile_and_stays_on_screen() {
        let canvas = (1280.0, 720.0);
        let middle = surface_box(Placement { x: 500.0, y: 300.0, w: 200.0, h: 100.0 }, (400.0, 420.0), canvas);
        assert_eq!((middle.x, middle.y), (400.0, 140.0));
        let corner = surface_box(Placement { x: 1200.0, y: 0.0, w: 70.0, h: 70.0 }, (400.0, 420.0), canvas);
        assert_eq!((corner.x, corner.y), (870.0, 0.0), "the tile stays inside the box");
    }

    #[test]
    fn a_sideways_box_grows_from_the_named_edge_and_clamps_to_the_canvas() {
        let canvas = (1280.0, 720.0);
        let strip = Placement { x: 1090.0, y: 30.0, w: 70.0, h: 590.0 };
        let left = surface_box_sideways(strip, (560.0, 590.0), canvas, SurfaceAnchor::GrowLeft);
        assert_eq!((left.x, left.y, left.w, left.h), (600.0, 30.0, 560.0, 590.0), "the right edge stays at the tile's right edge");
        let middle = Placement { x: 200.0, y: 30.0, w: 70.0, h: 590.0 };
        let right = surface_box_sideways(middle, (560.0, 590.0), canvas, SurfaceAnchor::GrowRight);
        assert_eq!((right.x, right.y), (200.0, 30.0), "the left edge stays at the tile's left edge");
        let off = surface_box_sideways(Placement { x: 0.0, y: 0.0, w: 70.0, h: 590.0 }, (560.0, 590.0), canvas, SurfaceAnchor::GrowLeft);
        assert_eq!(off.x, 10.0, "clamped to the 10 px margin");
        let far = surface_box_sideways(strip, (560.0, 590.0), canvas, SurfaceAnchor::GrowRight);
        assert_eq!(far.x, 710.0, "a right-edge strip's GrowRight box clamps inside the canvas");
    }

    #[test]
    fn a_strip_wears_the_strip_radius_in_both_materials() {
        let sea = Theme::normalize(&serde_json::json!({ "id": "sea-glass" }));
        let classic = Theme::normalize(&serde_json::json!({ "id": "nothing-classic" }));
        assert_eq!(tile_radius(&sea, true), sea.radius_strip);
        assert_eq!(tile_radius(&classic, true), classic.radius_strip, "the slider reaches flat glass too");
        assert_ne!(classic.radius_strip, classic.radius_card);
        assert_eq!(tile_radius(&sea, false), sea.radius_card);
        assert_eq!(tile_radius(&classic, false), classic.radius_card);
    }

    #[test]
    fn inside_clip_rounded_keeps_strip_sea_glass_and_open_skips_static_nothing_dark() {
        let sea = Theme::normalize(&serde_json::json!({ "id": "sea-glass" }));
        let dark = Theme::normalize(&serde_json::json!({ "id": "nothing-dark" }));
        assert!(!inside_needs_clip_rounded(false, false, false, &dark), "closed static card in flat dark skips clip_rounded");
        assert!(inside_needs_clip_rounded(false, false, true, &dark), "Telegram strip keeps clip_rounded");
        assert!(inside_needs_clip_rounded(false, true, false, &dark), "open card keeps clip_rounded");
        assert!(inside_needs_clip_rounded(false, false, false, &sea), "Sea Glass sheen/grain keeps clip_rounded");
        assert!(!inside_needs_clip_rounded(true, false, true, &sea), "clear cards never clip");
    }

    #[test]
    fn tile_grain_clamps_edge_tiles_to_area() {
        let rects = tile_grain_rects((0.0, 0.0), (64.0, 64.0), (100.0, 80.0));
        assert_eq!(rects, vec![
            (0.0, 0.0, 64.0, 64.0),
            (64.0, 0.0, 36.0, 64.0),
            (0.0, 64.0, 64.0, 16.0),
            (64.0, 64.0, 36.0, 16.0),
        ]);
        let grain = rune::Pixels::new();
        let _ = tile_grain(rune::el::el(), &grain, (64.0, 64.0), (0.0, 0.0), (100.0, 80.0));
    }
}
