//! Arrange mode (`enterArrangeMode`, `setupDragReorder`, `snapMove`, `leaveArrangeMode` in
//! `unidtk-core.js`; `.arrange-bar` in `styles.css`): the island at the right (or left)
//! edge with the hint, the side toggle, "+ Папка", "+ Виджет", "Отменить" and "Готово";
//! cards dragged with a 10 px magnet to the screen edges and to each other at a 12 px gap, Alt
//! placing freely; resize handles; "×" taking a widget off the desk. Drafts stay in the host
//! until "Готово", which pins every card to its nearest corner and writes them in one
//! `desk_apply` from the revision the session started at (`r[desk.positions]`).

use std::collections::BTreeMap;

use rune::el::{col, el, row, text, El};
use serde_json::{json, Value};

use crate::desk::Placement;

pub const SNAP_MAGNET: f32 = 10.0;
pub const SNAP_GAP: f32 = 12.0;
const MIN_SIDE: f32 = 64.0;
const MAX_SIDE: f32 = 800.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    Corner,
}

/// One arrange session.
pub struct Arrange {
    /// The layout revision the session started at; "Готово" is refused if it moved on.
    pub base_rev: u64,
    /// The whole layout as the session found it, for "Отменить".
    pub snapshot: Value,
    /// Where each card the host draws is now, by widget id.
    pub drafts: BTreeMap<String, Placement>,
    /// Folders created during the session; "Отменить" deletes them.
    pub created_folders: Vec<String>,
    pub side_right: bool,
    pub folder_form: bool,
    pub folder_name: rune::TextEdit,
    pub folder_icon: &'static str,
    pub add_popover: bool,
    /// The "+ Виджет" popover's canonical morph, drawn while open or folding.
    pub popover_morph: Option<crate::surface::Morph>,
    /// A card is being dragged: the island steps aside.
    pub dragging: bool,
    /// The card being dragged (`.widget-card.dragging`).
    pub dragged: Option<String>,
    /// The geometry a drag started from.
    pub grab: Option<Placement>,
}

impl Arrange {
    pub fn new(base_rev: u64, snapshot: Value, drafts: BTreeMap<String, Placement>, side_right: bool) -> Arrange {
        Arrange {
            base_rev,
            snapshot,
            drafts,
            created_folders: Vec::new(),
            side_right,
            folder_form: false,
            folder_name: rune::TextEdit::new("").with_input_budget(rune::InputBudget::chars(40).user_input_only()),
            folder_icon: "folder",
            add_popover: false,
            popover_morph: None,
            dragging: false,
            dragged: None,
            grab: None,
        }
    }
}

/// `snapMove`: where a dragged card settles. The nearest screen edge (12 px in) or neighbour
/// line within the 10 px magnet, else where the pointer put it; never off the screen.
pub fn snap_move(id: &str, raw: (f32, f32), size: (f32, f32), canvas: (f32, f32), others: &BTreeMap<String, Placement>, free: bool) -> (f32, f32) {
    if free {
        return (raw.0.round(), raw.1.round());
    }
    let (w, h) = size;
    let mut xs = vec![SNAP_GAP, canvas.0 - w - SNAP_GAP];
    let mut ys = vec![SNAP_GAP, canvas.1 - h - SNAP_GAP];
    for (other_id, o) in others {
        if other_id == id || o.w <= 0.0 || o.h <= 0.0 {
            continue;
        }
        xs.extend([o.x, o.x + o.w - w, o.x + o.w + SNAP_GAP, o.x - SNAP_GAP - w]);
        ys.extend([o.y, o.y + o.h - h, o.y + o.h + SNAP_GAP, o.y - SNAP_GAP - h]);
    }
    let settle = |raw: f32, lines: &[f32]| {
        let (mut best, mut distance) = (raw, SNAP_MAGNET);
        for line in lines {
            let d = (line - raw).abs();
            if d < distance {
                best = *line;
                distance = d;
            }
        }
        best.round()
    };
    let clamp = |v: f32, max: f32| if max > 0.0 { v.clamp(0.0, max) } else { 0.0 };
    (clamp(settle(raw.0, &xs), canvas.0 - w), clamp(settle(raw.1, &ys), canvas.1 - h))
}

/// The resize of a card from `start` by the pointer's travel: one side, or the corner; Alt
/// stretches symmetrically round the centre. Sides stay within 64..800 px.
pub fn resize(start: Placement, edge: Edge, delta: (f32, f32), symmetric: bool) -> Placement {
    let k = if symmetric { 2.0 } else { 1.0 };
    let clamp = |v: f32| v.round().clamp(MIN_SIDE, MAX_SIDE);
    let mut next = start;
    match edge {
        Edge::Corner => {
            next.w = clamp(start.w + delta.0 * k);
            next.h = clamp(start.h + delta.1 * k);
            if symmetric {
                next.x = start.x - (next.w - start.w) / 2.0;
                next.y = start.y - (next.h - start.h) / 2.0;
            }
        }
        Edge::Left | Edge::Right => {
            let raw = if edge == Edge::Right { delta.0 } else { -delta.0 };
            next.w = clamp(start.w + raw * k);
            let grown = next.w - start.w;
            if symmetric {
                next.x = start.x - grown / 2.0;
            } else if edge == Edge::Left {
                next.x = start.x - grown;
            }
        }
        Edge::Top | Edge::Bottom => {
            let raw = if edge == Edge::Bottom { delta.1 } else { -delta.1 };
            next.h = clamp(start.h + raw * k);
            let grown = next.h - start.h;
            if symmetric {
                next.y = start.y - grown / 2.0;
            } else if edge == Edge::Top {
                next.y = start.y - grown;
            }
        }
    }
    next
}

/// `pinToNearestCorner`: the corner nearer the card's centre, with the distance to it.
pub fn pin(at: Placement, canvas: (f32, f32)) -> Value {
    let right = at.x + at.w / 2.0 > canvas.0 / 2.0;
    let bottom = at.y + at.h / 2.0 > canvas.1 / 2.0;
    let anchor = format!("{}{}", if bottom { "b" } else { "t" }, if right { "r" } else { "l" });
    json!({
        "x": at.x.round(), "y": at.y.round(), "w": at.w.round(), "h": at.h.round(),
        "anchor": anchor,
        "ax": if right { (canvas.0 - at.x - at.w).round() } else { at.x.round() },
        "ay": if bottom { (canvas.1 - at.y - at.h).round() } else { at.y.round() },
    })
}

/// Whether Alt is down now: the kernel's hook passes Alt to Windows, so the host reads it.
#[cfg(windows)]
pub fn alt_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU};
    unsafe { (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
pub fn alt_down() -> bool {
    false
}

/// `.resize-handle`: 4 px strips 2 px inside the card's sides (10 px short of the corners),
/// and a 12 px corner; the corner and the top and bottom strips only on special cards.
/// Narrow cards (`w < 36`) omit the left/right strips so their middle stays draggable, and give
/// their top/bottom-corner handles full width so they never collapse to zero.
/// They fade in on the transient token as arrange mode starts, and turn 20 % on hover.
pub fn handles(look: &crate::controls::Look, at: Placement, special: bool) -> Vec<(Edge, El)> {
    use crate::motion::{Token, EASE};
    // `transition: opacity var(--dur-transient) ease, background var(--dur-transient) ease`.
    let fade = look.motion.presence(rune::Transition::opacity(), Token::Transient, EASE, Some(EASE));
    let ease = look.motion.tween(look.motion.duration(Token::Transient), EASE);
    let strip = |x: f32, y: f32, w: f32, h: f32| {
        el().absolute(x, y).size(w, h).fill(look.elev.alpha(0.05)).hover_fill(look.elev.alpha(0.2)).hover_motion(ease, ease).transition(fade)
    };
    let narrow = at.w < 36.0;
    let mut out = Vec::new();
    if !narrow {
        out.push((Edge::Left, strip(2.0, 10.0, 4.0, (at.h - 20.0).max(0.0))));
        out.push((Edge::Right, strip(at.w - 6.0, 10.0, 4.0, (at.h - 20.0).max(0.0))));
    }
    if special {
        if narrow {
            let grip_h = 12.0_f32.min((at.h * 0.2).max(6.0));
            out.push((
                Edge::Top,
                el().absolute(0.0, 0.0).size(at.w, grip_h.min(8.0)).radius(2.0)
                    .fill(look.accent.alpha(0.32)).hover_fill(look.accent.alpha(0.55)).hover_motion(ease, ease).transition(fade),
            ));
            out.push((
                Edge::Corner,
                el().absolute(0.0, (at.h - grip_h).max(0.0)).size(at.w, grip_h).radius(2.0)
                    .fill(look.accent.alpha(0.45)).border(1.0, look.scrim.alpha(0.22)).hover_fill(look.accent.alpha(0.7)).hover_motion(ease, ease).transition(fade),
            ));
        } else {
            out.push((Edge::Top, strip(10.0, 2.0, (at.w - 20.0).max(0.0), 4.0)));
            out.push((Edge::Bottom, strip(10.0, at.h - 6.0, (at.w - 20.0).max(0.0), 4.0)));
            out.push((
                Edge::Corner,
                el().absolute(at.w - 14.0, at.h - 14.0).size(12.0, 12.0).radius(2.0)
                    .fill(look.elev.alpha(0.3)).border(1.0, look.scrim.alpha(0.22)).transition(fade),
            ));
        }
    }
    out
}

/// `.widget-instance-remove`: a 28 px hit target round "×" inside the card's top right, or
/// centred above a narrow card so it never covers the top handle or drag shaft (#531).
pub fn remove_button(look: &crate::controls::Look, at: Placement, key: String) -> El {
    let cross = [([18.0, 6.0], [6.0, 18.0]), ([6.0, 6.0], [18.0, 18.0])];
    let (x, y) = if at.w < 36.0 { ((at.w - 28.0) / 2.0, -32.0) } else { (at.w - 32.0, 4.0) };
    col().key(key).label("Убрать виджет").absolute(x, y).size(28.0, 28.0).radius(14.0)
        .fill(look.scrim.alpha(0.64)).border(1.0, look.elev.alpha(0.24))
        .hover_fill(look.status_error.alpha(0.85)).hover_border(look.elev.alpha(0.38))
        .focusable(true).focus_ring(2.0, 2.0, look.accent)
        .items_center().justify_center()
        .child(el().size(12.0, 12.0).shape(crate::controls::glyph(&cross, rune::Color::WHITE.alpha(0.92), 2.4)))
}

/// The dots of the arrange grid: one every 32 px in 22 % ink, the canvas's background
/// (`body.edit-mode .widgets-canvas`), so they start at its corner.
pub fn grid(look: &crate::controls::Look, area: Placement) -> El {
    let mut shape = rune::Shape::new();
    let canvas = (area.x + area.w, area.y + area.h);
    let mut y = area.y + 16.0;
    while y < canvas.1 {
        let mut x = area.x + 16.0;
        while x < canvas.0 {
            shape = shape.fill(
                (0..6).map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / 6.0;
                    [x + 1.0 * a.cos(), y + 1.0 * a.sin()]
                }).collect::<Vec<_>>(),
                look.fg.alpha(0.22),
            );
            x += 32.0;
        }
        y += 32.0;
    }
    el().absolute(0.0, 0.0).size(canvas.0, canvas.1).shape(shape)
}

/// `.arrange-bar`: 188 px wide, 12 px from the right (or left) edge, its bottom 133 px below
/// the middle so the folder form grows upward; it slides 24 px in on `expoOut`.
pub fn bar_frame(look: &crate::controls::Look, theme: &crate::theme::Theme, canvas: (f32, f32), side_right: bool, dragging: bool, children: Vec<El>, rect: &rune::Live<[f32; 4]>) -> El {
    let motion = theme.motion();
    // The island's wash is the theme's `surfaceOpacity` token, not a hardcoded alpha
    // (`r[theme.tokens-only]`).
    let spec = crate::surface_chrome::SurfaceSpec::popup(theme.panel_surface_color(), 16.0);
    let mut bar = col().key("hit:arrange-bar").label("Расстановка виджетов").on_press(|_: &mut crate::Host| {})
        .w(188.0).padding(14.0).gap(8.0).radius(16.0)
        .border(1.0, look.elev.alpha(theme.border_opacity.max(0.14))).border_layout()
        .drawn_rect_into(rect);
    if let Some(fx) = crate::surface_chrome::glass_effect_layer(theme, &spec) {
        bar = bar.child(fx);
    } else {
        bar = bar.fill(look.surface.alpha(theme.surface_opacity));
    }
    // `box-shadow: var(--theme-surface-shadow)`, as the menu panel wears it.
    let mut bar = crate::menu::surface_shadow(bar, theme, look)
        .opacity(if dragging { 0.3 } else { 1.0 })
        .opacity_motion(motion.tween(motion.duration(crate::motion::Token::Hover), crate::motion::STANDARD))
        // `arrange-island-in`: 24 px in on `expoOut` over the motion token; `[hidden]` goes at once.
        .transition(motion.presence(
            rune::Transition::offset(if side_right { 24.0 } else { -24.0 }, 0.0).combined(rune::Transition::opacity()),
            crate::motion::Token::Motion,
            crate::motion::EXPO_OUT,
            None,
        ));
    for child in children {
        bar = bar.child(child);
    }
    // Hung from its bottom edge: a column the height of the canvas down to that edge.
    let bottom = canvas.1 / 2.0 + 133.0;
    let x = if side_right { canvas.0 - 12.0 - 188.0 } else { 12.0 };
    col().absolute(x, 0.0).w(188.0).h(bottom).justify_end().child(bar)
}

pub fn hint(look: &crate::controls::Look) -> El {
    el().mb(4.0).child(text("Перетаскивайте виджеты\nEsc — отменить").font(look.font(12.0, 400.0).lh(12.0 * 1.4)).color(look.fg.alpha(0.78)).wrap())
}

/// The folder icons the island offers (`.arrange-folder-icons`): four of the nine.
pub const BAR_FOLDER_ICONS: [(&str, &str); 4] = [("folder", "Папка"), ("gamepad", "Игры"), ("code", "Работа"), ("globe", "Сайты")];

pub fn row_of(children: Vec<El>) -> El {
    children.into_iter().fold(row().w_full().justify_between(), |r, c| r.child(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(x: f32, y: f32, w: f32, h: f32) -> Placement {
        Placement { x, y, w, h }
    }

    #[test]
    fn a_card_snaps_to_the_screen_edge_and_to_a_neighbour() {
        let canvas = (1280.0, 720.0);
        let mut others = BTreeMap::new();
        others.insert("glyph".to_string(), place(600.0, 100.0, 50.0, 200.0));
        // 5 px from the 12 px edge line: it snaps.
        assert_eq!(snap_move("clock", (17.0, 300.0), (200.0, 190.0), canvas, &others, false).0, 12.0);
        // Right of the neighbour, 12 px apart: 600 + 50 + 12 = 662.
        assert_eq!(snap_move("clock", (668.0, 400.0), (200.0, 190.0), canvas, &others, false).0, 662.0);
        // Out of the magnet: as the pointer put it, rounded and kept on screen.
        assert_eq!(snap_move("clock", (300.4, -40.0), (200.0, 190.0), canvas, &others, false), (300.0, 0.0));
        // Alt: free.
        assert_eq!(snap_move("clock", (17.0, 300.0), (200.0, 190.0), canvas, &others, true), (17.0, 300.0));
    }

    #[test]
    fn resizing_keeps_the_far_side_or_the_centre() {
        let start = place(100.0, 100.0, 200.0, 190.0);
        let left = resize(start, Edge::Left, (-20.0, 0.0), false);
        assert_eq!((left.x, left.w), (80.0, 220.0));
        let sym = resize(start, Edge::Corner, (10.0, 10.0), true);
        assert_eq!((sym.x, sym.y, sym.w, sym.h), (90.0, 90.0, 220.0, 210.0));
        assert_eq!(resize(start, Edge::Bottom, (0.0, -500.0), false).h, 64.0);
        assert_eq!(resize(start, Edge::Right, (900.0, 0.0), false).w, 800.0);
    }

    #[test]
    fn done_pins_each_card_to_its_nearest_corner() {
        let canvas = (1280.0, 720.0);
        assert_eq!(pin(place(1000.0, 500.0, 200.0, 100.0), canvas)["anchor"], "br");
        let tr = pin(place(1000.0, 10.0, 200.0, 100.0), canvas);
        assert_eq!((tr["anchor"].as_str(), tr["ax"].as_f64(), tr["ay"].as_f64()), (Some("tr"), Some(80.0), Some(10.0)));
        assert_eq!(pin(place(10.0, 10.0, 100.0, 100.0), canvas)["anchor"], "tl");
    }

    #[test]
    fn narrow_cards_keep_drag_body_clear_and_expose_vertical_handles() {
        let theme = crate::theme::Theme::nothing_classic();
        let look = crate::controls::Look::panel(&theme);
        let narrow_edges: Vec<Edge> = handles(&look, place(0.0, 0.0, 14.0, 167.0), true).into_iter().map(|(e, _)| e).collect();
        assert!(!narrow_edges.contains(&Edge::Left) && !narrow_edges.contains(&Edge::Right), "side handles must not eat a narrow card's drag body");
        assert!(narrow_edges.contains(&Edge::Top) && narrow_edges.contains(&Edge::Corner));

        let wide_edges: Vec<Edge> = handles(&look, place(0.0, 0.0, 200.0, 190.0), true).into_iter().map(|(e, _)| e).collect();
        assert_eq!(wide_edges, vec![Edge::Left, Edge::Right, Edge::Top, Edge::Bottom, Edge::Corner]);
    }
}
