//! Native Rune rendering and layout caching for Micrographics.
//!
//! Draws all 11 cell kinds (`val`, `lbl`, `chip`, `outline`, `disk`, `burst`, `off`, `warning`,
//! `ic`, `daytrack`, `chance`), all 3 backdrop layouts (`bare`, `panel`, `pills`) on Schema v5
//! tokens (`r[theme.tokens-only]`), overflow scrolling, and arrange-mode controls.
//!
//! Window region (`r[shell.window-region]`): the outer `ambient:micrographics` wrapper is NOT
//! a hit key. Only actual visible pills (`card:mg-pill:*`), bare group runs (`widget:mg-run:*`),
//! the panel (`card:micrographics`), overflow viewport (`hit:mg-scroll`), and arrange tools
//! (`hit:mg-*`) enter `SetWindowRgn`, so empty space around docks stays click-through.

use rune::el::{col, el, row, text, Align, El};
use rune::{Color, Pixels, ScrollSpec, Shadow, TextStyle};
use unidtk_ui::card;
use unidtk_ui::controls::{self, Look};
use unidtk_ui::widget::{CardColorMode, Placement, Theme, View};

use crate::composition::{
    accessible_label, build_tokens, group_runs, route_elements, toolbar_position, AtomKind,
    ElementBox, GroupRun, LayoutBox, PlacedAtom, RouteAnchor, RouteResult, Style, Token,
    PILL_PAD_X, PILL_PAD_Y,
};
use crate::glyphs;
use crate::{LayoutMode, Micrographics};

#[derive(Clone, PartialEq, Eq)]
pub struct CacheKey {
    pub tokens_sig: Vec<(String, String, AtomKind, String, Option<&'static str>, bool, bool)>,
    pub scale_bits: u32,
    pub style: Style,
    pub layout_mode: LayoutMode,
    pub font_mono: &'static str,
    pub light_surface: bool,
    pub anchor_x_bits: u32,
    pub anchor_y_bits: u32,
    pub area_w_bits: u32,
    pub area_h_bits: u32,
    pub docks_key: Vec<(u32, u32, u32, u32)>,
}

pub struct CachedLayout {
    pub key: CacheKey,
    pub tokens: Vec<Token>,
    pub route: RouteResult,
    pub runs: Vec<GroupRun>,
    pub a11y_label: String,
}

fn shadow(x: f32, y: f32, blur: f32, spread: f32, color: Color, inset: bool) -> Shadow {
    Shadow { x, y, blur, spread, color, inset }
}

fn mono_style(theme: &Theme, em: f32, weight: f32) -> TextStyle {
    TextStyle::new(em, weight).family(Theme::family(theme.font_mono)).lh(em * 1.2)
}

fn measure_token(token: &Token, theme: &Theme, em: f32, light_surface: bool, max_atom_w: f32) -> (f32, f32) {
    let min_h = 1.5 * em;
    match token.kind {
        AtomKind::Ic => {
            let side = if token.group == "condition" { 2.0 * em } else { 1.5 * em };
            (side.min(max_atom_w), side)
        }
        AtomKind::Disk => {
            let side = 1.45 * em;
            (side.min(max_atom_w), side)
        }
        AtomKind::Daytrack => ((3.0 * em).min(max_atom_w), 0.5 * em),
        AtomKind::Chance => {
            let style = mono_style(theme, em, 400.0);
            let pad_l = 1.8 * em;
            let max_text = (max_atom_w - pad_l - 6.0).max(1.0);
            let (tw, th) = rune::text::measure(&token.text, &[], style, Some(max_text));
            let w = (pad_l + tw.ceil() + 6.0).max(4.2 * em).min(max_atom_w);
            let h = (th.ceil() + 6.0).max(min_h);
            (w, h)
        }
        AtomKind::Chip | AtomKind::Outline => {
            let pad_x = 0.3 * em;
            let style = mono_style(theme, em, 400.0);
            let max_text = (max_atom_w - 2.0 * pad_x - 2.0).max(1.0);
            let (tw, th) = rune::text::measure(&token.text, &[], style, Some(max_text));
            ((tw.ceil() + 2.0 * pad_x + 2.0).min(max_atom_w), (th.ceil() + 6.0).max(min_h))
        }
        AtomKind::Burst => {
            let pad_x = 0.4 * em;
            let pad_y = 0.22 * em;
            let style = mono_style(theme, em, 400.0);
            let max_text = (max_atom_w - 2.0 * pad_x - 2.0).max(1.0);
            let (tw, th) = rune::text::measure(&token.text, &[], style, Some(max_text));
            ((tw.ceil() + 2.0 * pad_x + 2.0).min(max_atom_w), (th.ceil() + 2.0 * pad_y).max(min_h))
        }
        AtomKind::Val | AtomKind::Lbl | AtomKind::Off | AtomKind::Warning => {
            let weight = if token.kind == AtomKind::Val && light_surface { 500.0 } else { 400.0 };
            let style = mono_style(theme, em, weight);
            let max_text = (max_atom_w - 10.0).max(1.0);
            let (tw, th) = rune::text::measure(&token.text, &[], style, Some(max_text));
            ((tw.ceil() + 10.0).min(max_atom_w), (th.ceil() + 6.0).max(min_h))
        }
    }
}

/// Ensures `mg.cache` holds an up-to-date routed layout for the current inputs.
pub fn compute_layout(mg: &Micrographics, v: &View<'_>) -> (LayoutMode, f32, Style, (f32, f32)) {
    let layout_mode = LayoutMode::from_theme(v.theme);
    let scale = mg.effective_scale();
    let style = mg.effective_style();
    let anchor = mg.effective_anchor();
    let area = v.desk_area;

    let mut caps: Vec<&'static str> = Vec::new();
    let mut obstacles: Vec<Placement> = Vec::with_capacity(v.docks.len());
    let mut docks_key: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(v.docks.len());
    for d in v.docks {
        if d.rect.x < area.w && d.rect.y < area.h && d.rect.x + d.rect.w > 0.0 && d.rect.y + d.rect.h > 0.0 {
            for &cap in &d.capabilities {
                if !caps.contains(&cap) {
                    caps.push(cap);
                }
            }
        }
        obstacles.push(d.rect);
        docks_key.push((d.rect.x.to_bits(), d.rect.y.to_bits(), d.rect.w.to_bits(), d.rect.h.to_bits()));
    }

    let tokens = build_tokens(&v.now, mg.weather.as_ref(), mg.volume, mg.online, &caps, style);
    let tokens_sig = tokens
        .iter()
        .map(|t| (t.id.clone(), t.group.clone(), t.kind, t.text.clone(), t.glyph, t.secondary, t.break_before))
        .collect();
    let light_surface = v.theme.is_light_surface();
    let key = CacheKey {
        tokens_sig,
        scale_bits: scale.to_bits(),
        style,
        layout_mode,
        font_mono: v.theme.font_mono,
        light_surface,
        anchor_x_bits: anchor.0.to_bits(),
        anchor_y_bits: anchor.1.to_bits(),
        area_w_bits: area.w.to_bits(),
        area_h_bits: area.h.to_bits(),
        docks_key,
    };

    let mut cache = mg.cache.borrow_mut();
    let cache_hit = cache.as_ref().is_some_and(|c| c.key == key);
    if !cache_hit {
        let em = 22.0 * scale;
        let max_atom_w = (area.w - 16.0).max(1.0);
        let elements: Vec<ElementBox> = tokens
            .iter()
            .enumerate()
            .map(|(i, token)| {
                let (w, h) = measure_token(token, v.theme, em, light_surface, max_atom_w);
                ElementBox {
                    token_idx: i,
                    id: token.id.clone(),
                    group: token.group.clone(),
                    is_symbol: token.is_symbol(),
                    break_before: token.break_before,
                    w,
                    h,
                }
            })
            .collect();
        let previous = cache
            .as_ref()
            .filter(|c| {
                c.key.anchor_x_bits == key.anchor_x_bits
                    && c.key.anchor_y_bits == key.anchor_y_bits
                    && c.key.scale_bits == key.scale_bits
                    && c.key.style == key.style
                    && c.key.layout_mode == key.layout_mode
            })
            .map(|c| c.route.layout);
        let route = route_elements(
            &elements,
            &RouteAnchor {
                x: anchor.0,
                scale,
                style,
                pills: layout_mode == LayoutMode::Pills,
                previous,
            },
            (area.w, area.h),
            &obstacles,
        );
        let runs = group_runs(&route.placed);
        let a11y_label = accessible_label(&tokens);
        *cache = Some(CachedLayout { key, tokens, route, runs, a11y_label });
    }
    (layout_mode, scale, style, anchor)
}

/// Paints a unified Schema v5 card backdrop at window coordinates `(wx, wy)` of size `(w, h)`.
/// Shader themes get the live refracting glass body as a sibling under the clipped content
/// (`r[shell.one-morph]`); non-shader themes keep the exact tinted-card path (static blurred
/// backdrop + optical paint + sheen + tiled grain), pixel-faithful to `card.rs`.
fn surface_box(
    v: &View<'_>,
    key: String,
    label: Option<String>,
    wx: f32,
    wy: f32,
    w: f32,
    h: f32,
    tint: Color,
    radius: f32,
    backdrop: Option<(&Pixels, (f32, f32))>,
    inner_children: Vec<El>,
) -> El {
    let theme = v.theme;
    // One optical spec drives both paths (`r[theme.tokens-only]`, `r[shell.one-morph]`).
    let glass = theme.uses_glass_shader();
    let spec = unidtk_ui::widget::SurfaceSpec::tile(tint, radius).with_editing(v.arranging);
    let mut clipped = el().absolute(0.0, 0.0).size(w, h).clip_rounded(radius);
    if !glass {
        // Non-shader themes keep the exact sheen + grain of the tinted-card path; a shader
        // theme's glass body carries its own optics, so both would be redundant inside it.
        if theme.glass_sheen > 0.0 {
            clipped = clipped.child(
                el().absolute(0.0, 0.0)
                    .size(w, h)
                    .radial_gradient(
                        [0.18, 0.08],
                        [1.2 * w, 0.95 * h],
                        [(0.0, Color::WHITE.alpha(theme.glass_sheen * 0.7)), (0.58, Color::WHITE.alpha(0.0))],
                    ),
            );
        }
        if theme.glass_grain > 0.0 {
            let (grain, (gw, gh)) = v.grain();
            if gw > 0.0 && gh > 0.0 {
                let mut gx = 0.0;
                while gx < w {
                    clipped = clipped.child(el().absolute(gx, 0.0).size(gw, gh).pixels(grain));
                    gx += gw;
                }
            }
        }
    }
    for child in inner_children {
        clipped = clipped.child(child);
    }

    let mut painted = el().key(key).absolute(0.0, 0.0).size(w, h);
    if glass {
        // Shader themes paint no opaque body fill here: the sibling glass layer renders the
        // refracting body, so this keeps only the hairline border and the outer shadow.
        painted = unidtk_ui::surface_chrome::paint_surface(painted, theme, &spec);
    } else {
        painted = card::paint(painted, theme, tint, radius, false, v.arranging);
    }
    if let Some(lbl) = label {
        painted = painted.label(lbl);
    }
    if v.highlighted {
        painted = painted.outline(2.0, 4.0, theme.accent);
    }
    painted = painted.child(clipped);

    let mut wrap = el().absolute(wx, wy).size(w, h);
    if glass {
        // The GPU glass body sits as a direct sibling under the clipped content, never inside
        // the `clip_rounded` (which would cut the lens bleed), with zero static blurred
        // backdrop Pixels: the shader refracts the live wallpaper itself (`r[shell.one-morph]`).
        if let Some(layer) = unidtk_ui::surface_chrome::glass_effect_layer(theme, &spec) {
            wrap = wrap.child(layer);
        }
    } else if let Some((pixels, canvas)) = backdrop {
        wrap = wrap.child(
            el().absolute(0.0, 0.0)
                .size(w, h)
                .clip_rounded(radius)
                .child(el().absolute(-wx, -wy).size(canvas.0, canvas.1).pixels(pixels)),
        );
    }
    wrap.child(painted)
}

fn render_atom(token: &Token, placed: &PlacedAtom, ox: f32, oy: f32, v: &View<'_>, em: f32, ink: Color, light_surface: bool) -> El {
    let theme = v.theme;
    let x = placed.x - ox;
    let y = placed.y - oy;
    let w = placed.w;
    let h = placed.h;
    let alpha = if token.secondary { 0.9 } else { 1.0 };
    let color = ink.alpha(ink.a * alpha);
    let weight = if token.kind == AtomKind::Val && light_surface { 500.0 } else { 400.0 };
    let mut style = mono_style(theme, em, weight);
    if matches!(token.kind, AtomKind::Val | AtomKind::Chance) {
        style = style.features("'tnum' 1");
    }
    let hi = Color::WHITE;

    let mut atom = el().absolute(x, y).size(w, h).items_center().justify_center();

    match token.kind {
        AtomKind::Ic => {
            let icon_side = (w.min(h) - 6.0).max(8.0);
            let svg_markup = glyphs::svg(token.glyph.unwrap_or("cloud"));
            atom = atom.child(v.svg(svg_markup, icon_side, color));
        }
        AtomKind::Daytrack => {
            let pct = token.text.parse::<f32>().unwrap_or(0.0).clamp(0.0, 100.0);
            let fill_w = (w * pct / 100.0).clamp(0.0, w);
            if light_surface {
                let r = h / 2.0;
                atom = atom
                    .radius(r)
                    .clip_rounded(r)
                    .fill(color.alpha(0.18))
                    .child(el().absolute(0.0, 0.0).size(fill_w, h).radius(r).fill(color));
            } else {
                atom = atom
                    .border(1.0, color)
                    .child(el().absolute(0.0, 0.0).size(fill_w, h).fill(color));
            }
        }
        AtomKind::Chance => {
            let pct = token.text.trim_end_matches('%').parse::<f32>().unwrap_or(0.0).clamp(0.0, 100.0);
            let ring_side = 1.5 * em;
            let ring_y = ((h - ring_side) / 2.0).max(0.0);
            let text_x = 1.8 * em;
            atom = el()
                .absolute(x, y)
                .size(w, h)
                .child(
                    el().absolute(0.0, ring_y)
                        .size(ring_side, ring_side)
                        .shape(glyphs::chance_ring_shape(ring_side, pct, color)),
                )
                .child(
                    el().absolute(text_x, 0.0)
                        .size((w - text_x).max(0.0), h)
                        .items_center()
                        .child(text(token.text.clone()).font(style).color(color).single_line()),
                );
        }
        AtomKind::Chip | AtomKind::Disk => {
            let r = 999.0_f32.min(w.min(h) / 2.0);
            if light_surface {
                atom = atom
                    .radius(r)
                    .linear_gradient(170f32.to_radians(), [(0.0, hi.alpha(0.95)), (1.0, hi.alpha(0.72))])
                    .box_shadow(shadow(0.0, 1.0, 0.0, 0.0, hi, true))
                    .box_shadow(shadow(0.0, 1.0, 3.0, 0.0, ink.alpha(0.22), false))
                    .child(text(token.text.clone()).font(style).color(color).align(Align::Center).single_line());
            } else {
                atom = atom
                    .radius(r)
                    .fill(theme.accent)
                    .child(text(token.text.clone()).font(style).color(theme.on_accent).align(Align::Center).single_line());
            }
        }
        AtomKind::Burst => {
            let (bg, fg) = if light_surface {
                (hi.alpha(0.88), color)
            } else {
                (theme.accent, theme.bg_base)
            };
            atom = atom
                .child(el().absolute(0.0, 0.0).size(w, h).shape(glyphs::burst_shape(w, h, bg)))
                .child(text(token.text.clone()).font(style).color(fg).align(Align::Center).single_line());
        }
        AtomKind::Outline => {
            let r = 999.0_f32.min(w.min(h) / 2.0);
            if light_surface {
                atom = atom
                    .radius(r)
                    .fill(hi.alpha(0.38))
                    .box_shadow(shadow(0.0, 1.0, 0.0, 0.0, hi.alpha(0.7), true))
                    .child(text(token.text.clone()).font(style).color(color).align(Align::Center).single_line());
            } else {
                atom = atom
                    .radius(r)
                    .border(1.0, color)
                    .child(text(token.text.clone()).font(style).color(color).align(Align::Center).single_line());
            }
        }
        AtomKind::Off => {
            let faded = color.alpha(color.a * 0.65);
            atom = atom
                .child(text(token.text.clone()).font(style).color(faded).align(Align::Center).single_line())
                .child(
                    el().absolute(4.0, (h / 2.0).round())
                        .size((w - 8.0).max(0.0), 1.0)
                        .fill(faded),
                );
        }
        AtomKind::Warning => {
            atom = atom
                .border_sides([0.0, 0.0, 1.0, 0.0], color)
                .border_dash(3.0, 3.0)
                .child(text(token.text.clone()).font(style).color(color).align(Align::Center).single_line());
        }
        AtomKind::Val | AtomKind::Lbl => {
            atom = atom.child(text(token.text.clone()).font(style).color(color).align(Align::Center).single_line());
        }
    }

    if v.arranging {
        let dash_col = if light_surface { ink.alpha(0.32) } else { theme.bg_elevated.alpha(0.32) };
        atom = atom.border(1.0, dash_col).border_dash(3.0, 3.0);
    }
    atom
}

fn wire_drag(element: El, v: &View<'_>) -> El {
    if v.arranging {
        element.on_drag(v.on_drag::<Micrographics>(|mg, drag, act| mg.on_anchor_drag(drag, act)))
    } else {
        element
    }
}

fn arrange_controls(
    mg: &Micrographics,
    v: &View<'_>,
    placed: &[PlacedAtom],
    bounds: &LayoutBox,
    style: Style,
) -> Vec<El> {
    let theme = v.theme;
    let look = Look::panel(theme);
    let area = v.desk_area;
    let docks: Vec<Placement> = v.docks.iter().map(|d| d.rect).collect();

    let status = mg.weather.as_ref().map(|w| w.location_status.as_str()).unwrap_or("");
    let show_location = !matches!(status, "available" | "retrying");
    let loc_busy = mg.location_pending || status == "requesting";
    let control_w = if show_location { 226.0 } else { 60.0 };
    let control_h = 28.0;
    let (tx, ty) = toolbar_position(placed, bounds, (area.w, area.h), &docks, control_w, control_h);
    let wx = area.x + tx;
    let wy = area.y + ty;

    let fade = v.motion.presence(
        rune::Transition::opacity(),
        unidtk_ui::widget::Token::Transient,
        unidtk_ui::motion::EASE,
        Some(unidtk_ui::motion::EASE),
    );
    let mut tools: Vec<El> = Vec::new();

    // Style switcher (`↻`)
    let style_btn = col()
        .key(format!("hit:mg-style:{}", v.id))
        .label(format!("Композиция: {}. Сменить", style.label()))
        .absolute(wx, wy)
        .size(28.0, 28.0)
        .radius(8.0)
        // Background fill, not ink: a shader theme takes the surface wash token so no opaque
        // brick covers the wallpaper; other themes keep the exact existing alpha.
        .fill(look.surface.alpha(if theme.uses_glass_shader() { theme.surface_opacity } else { 0.92 }))
        .border(1.0, look.elev.alpha(0.18))
        .hover_fill(look.elev.alpha(0.22))
        .transition(fade)
        .items_center()
        .justify_center()
        .child(v.svg(glyphs::STYLE_SWITCHER_SVG, 15.0, look.fg))
        .on_press(v.on::<Micrographics>(|mg, act| mg.cycle_style(act)));
    tools.push(style_btn);

    // Location permission button ("Определить место")
    if show_location {
        let label = if loc_busy { "Определяю…" } else { "Определить место" };
        let mut loc_btn = row()
            .key(format!("hit:mg-location:{}", v.id))
            .label(label)
            .absolute(wx + 32.0, wy)
            .h(28.0)
            .px(10.0)
            .radius(8.0)
            .fill(look.surface.alpha(if theme.uses_glass_shader() { theme.surface_opacity } else { 0.94 }))
            .border(1.0, look.fg.alpha(0.45))
            .hover_fill(look.elev.alpha(0.16))
            .transition(fade)
            .items_center()
            .justify_center()
            .opacity(if loc_busy { 0.6 } else { 1.0 })
            .child(text(label).font(mono_style(theme, 12.0, 400.0)).color(look.fg).single_line());
        if !loc_busy {
            loc_btn = loc_btn.on_press(v.on::<Micrographics>(|mg, act| mg.request_location(act)));
        }
        tools.push(loc_btn);
    }

    // Remove ("×") button
    let remove_x = wx + if show_location { 196.0 } else { 34.0 };
    let cross = [([18.0, 6.0], [6.0, 18.0]), ([6.0, 6.0], [18.0, 18.0])];
    let remove_btn = col()
        .key(format!("hit:remove:{}", v.id))
        .label("Убрать виджет")
        .absolute(remove_x, wy + 3.0)
        .size(22.0, 22.0)
        .radius(11.0)
        .fill(look.scrim.alpha(0.55))
        .border(1.0, look.elev.alpha(0.2))
        .hover_fill(look.status_error.alpha(0.75))
        .hover_border(look.elev.alpha(0.35))
        .transition(fade)
        .items_center()
        .justify_center()
        .child(el().size(12.0, 12.0).shape(controls::glyph(&cross, look.fg.alpha(0.88), 2.4)))
        .on_press(v.on::<Micrographics>(|_mg, act| act.hide()));
    tools.push(remove_btn);

    // Scale handle at bottom-right of the last atom (or overflow box)
    let (hx, hy) = if bounds.overflow {
        (area.x + bounds.x + (bounds.w - 16.0).max(0.0), area.y + bounds.y + (bounds.h - 16.0).max(0.0))
    } else if let Some(last) = placed.last() {
        (area.x + last.x + (last.w - 14.0).max(0.0), area.y + last.y + (last.h - 14.0).max(0.0))
    } else {
        (area.x + bounds.x + 164.0, area.y + bounds.y + 20.0)
    };
    let scale_handle = el()
        .key(format!("hit:mg-scale:{}", v.id))
        .label("Размер Micrographics")
        .absolute(hx, hy)
        .size(14.0, 14.0)
        .radius(3.0)
        .fill(look.accent.alpha(0.55))
        .hover_fill(look.accent.alpha(0.85))
        .border(1.0, look.scrim.alpha(0.3))
        .transition(fade)
        .on_drag(v.on_drag::<Micrographics>(|mg, drag, act| mg.on_scale_drag(drag, act)));
    tools.push(scale_handle);

    tools
}

/// Builds the complete Rune subtree for the ambient Micrographics layer.
pub fn view(mg: &Micrographics, v: &View<'_>) -> El {
    let (layout_mode, scale, style, _anchor) = compute_layout(mg, v);
    let area = v.desk_area;
    let theme = v.theme;
    let em = 22.0 * scale;
    let backdrop = v.backdrop();
    let (drag_dx, drag_dy) = mg.drag_offset();
    let dragging = mg.is_dragging();

    let cache_ref = mg.cache.borrow();
    let cached = cache_ref.as_ref().expect("computed");
    let tokens = &cached.tokens;
    let route = &cached.route;
    let runs = &cached.runs;
    let bounds = route.layout;

    // Update overflow bounds for wheel hit-testing (window coordinates).
    mg.overflow_rect.set(if bounds.overflow {
        Some(Placement {
            x: area.x + bounds.x,
            y: area.y + bounds.y,
            w: bounds.w,
            h: bounds.h,
        })
    } else {
        None
    });
    mg.content_max_scroll.set((bounds.content_h - bounds.h).max(0.0));

    // Non-hit outer key: stable Rune identity without adding empty desktop to `SetWindowRgn`.
    let mut root = el().key(format!("ambient:{}", v.id)).absolute(0.0, 0.0).size(v.canvas.0, v.canvas.1);

    if route.placed.is_empty() {
        if v.arranging {
            let look = Look::panel(theme);
            let rx = area.x + bounds.x + drag_dx;
            let ry = area.y + bounds.y + drag_dy;
            let recovery = wire_drag(
                row()
                    .key(format!("hit:mg-recovery:{}", v.id))
                    .label("MICROGRAPHICS")
                    .absolute(rx, ry)
                    .px(10.0)
                    .py(6.0)
                    .radius(8.0)
                    .fill(look.surface.alpha(0.88))
                    .border(1.0, look.accent.alpha(0.75))
                    .border_dash(3.0, 3.0)
                    .child(text("MICROGRAPHICS").font(mono_style(theme, 15.0, 500.0)).color(look.fg).single_line()),
                v,
            );
            root = root.child(recovery);
            for tool in arrange_controls(mg, v, &route.placed, &bounds, style) {
                root = root.child(tool);
            }
        }
        return root;
    }

    let mut content_layer = el().absolute(drag_dx, drag_dy).size(v.canvas.0, v.canvas.1);
    if dragging {
        content_layer = content_layer.opacity(0.88).raise();
    }

    if bounds.overflow {
        // Confined scrollable area when the desktop is completely crowded.
        let wx = area.x + bounds.x;
        let wy = area.y + bounds.y;
        let light_surface = theme.is_light_surface();
        let ink = if light_surface { theme.fg } else { theme.accent };
        let mut inner = el().size(bounds.content_w.max(bounds.w), bounds.content_h.max(bounds.h));
        for placed in &route.placed {
            if let Some(tok) = tokens.get(placed.token_idx) {
                inner = inner.child(render_atom(tok, placed, bounds.x, bounds.y, v, em, ink, light_surface));
            }
        }
        let mut scroller = col()
            .key(format!("hit:mg-scroll:{}", v.id))
            .label(cached.a11y_label.clone())
            .absolute(wx, wy)
            .size(bounds.w, bounds.h)
            .min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: false })
            .child(inner);
        if bounds.overlay {
            // Background fill, not ink: a shader theme takes the surface wash token so the
            // confined scroller never reads as an opaque brick over the wallpaper.
            let wash = if theme.uses_glass_shader() { theme.surface_opacity } else { 0.95 };
            scroller = scroller.fill(theme.bg_base.alpha(wash)).radius(theme.radius_card);
        }
        if v.highlighted {
            scroller = scroller.outline(2.0, 4.0, theme.accent);
        }
        content_layer = content_layer.child(wire_drag(scroller, v));
        // Overflow direction marker (`↕`)
        content_layer = content_layer.child(
            el().absolute(wx + (bounds.w - 18.0).max(0.0), wy + (bounds.h - 20.0).max(0.0))
                .size(18.0, 20.0)
                .fill(theme.bg_base.alpha(0.85))
                .items_center()
                .justify_center()
                .child(text("↕").font(mono_style(theme, 14.0, 400.0)).color(ink).single_line()),
        );
    } else {
        match layout_mode {
            LayoutMode::Pills => {
                let px = PILL_PAD_X * scale;
                let py = PILL_PAD_Y * scale;
                for (run_idx, run) in runs.iter().enumerate() {
                    let (tint_id, role, default_slot) = glyphs::tint_spec(&run.group);
                    let tint = theme.tint(tint_id, role, default_slot);
                    let light_card = theme.is_light_card(tint);
                    let ink = match theme.card_color_mode {
                        CardColorMode::Palette => theme.ink_on(tint),
                        CardColorMode::Single => {
                            if light_card { theme.fg } else { theme.accent }
                        }
                    };
                    let rx = run.left - px;
                    let ry = run.top - py;
                    let rw = (run.right - run.left) + 2.0 * px;
                    let rh = (run.bottom - run.top) + 2.0 * py;
                    let wx = area.x + rx;
                    let wy = area.y + ry;
                    let radius = theme.radius_strip.min(rw.min(rh) / 2.0);
                    let atoms: Vec<El> = run
                        .atoms
                        .iter()
                        .filter_map(|&idx| {
                            let placed = route.placed.get(idx)?;
                            let tok = tokens.get(placed.token_idx)?;
                            Some(render_atom(tok, placed, rx, ry, v, em, ink, light_card))
                        })
                        .collect();
                    let label = (run_idx == 0).then(|| cached.a11y_label.clone());
                    let pill = surface_box(
                        v,
                        format!("card:mg-pill:{}:{run_idx}", v.id),
                        label,
                        wx,
                        wy,
                        rw,
                        rh,
                        tint,
                        radius,
                        backdrop,
                        atoms,
                    );
                    content_layer = content_layer.child(wire_drag(pill, v));
                }
            }
            LayoutMode::Panel => {
                let tint = theme.tint("mg.date", "calendar", "blue");
                let light_card = theme.is_light_card(tint);
                let ink = match theme.card_color_mode {
                    CardColorMode::Palette => theme.ink_on(tint),
                    CardColorMode::Single => {
                        if light_card { theme.fg } else { theme.accent }
                    }
                };
                let pad_x = (8.0 * scale).round();
                let pad_y = (6.0 * scale).round();
                let px = (bounds.x - pad_x).max(0.0);
                let py = (bounds.y - pad_y).max(0.0);
                let pw = ((bounds.x + bounds.w + pad_x).min(area.w) - px).max(bounds.w);
                let ph = ((bounds.y + bounds.h + pad_y).min(area.h) - py).max(bounds.h);
                let wx = area.x + px;
                let wy = area.y + py;
                let atoms: Vec<El> = route
                    .placed
                    .iter()
                    .filter_map(|placed| {
                        let tok = tokens.get(placed.token_idx)?;
                        Some(render_atom(tok, placed, px, py, v, em, ink, light_card))
                    })
                    .collect();
                let panel = surface_box(
                    v,
                    format!("card:{}", v.id),
                    Some(cached.a11y_label.clone()),
                    wx,
                    wy,
                    pw,
                    ph,
                    tint,
                    theme.radius_card,
                    backdrop,
                    atoms,
                );
                content_layer = content_layer.child(wire_drag(panel, v));
            }
            LayoutMode::Bare => {
                let light_surface = theme.is_light_surface();
                let ink = if light_surface { theme.fg } else { theme.accent };
                for (run_idx, run) in runs.iter().enumerate() {
                    let rx = run.left;
                    let ry = run.top;
                    let rw = (run.right - run.left).max(1.0);
                    let rh = (run.bottom - run.top).max(1.0);
                    let wx = area.x + rx;
                    let wy = area.y + ry;
                    // `widget:` gives `RING = 8 pt` margin in `SetWindowRgn`, so highlight rings,
                    // arrange dashed borders, and glyph overhangs never clip on bare runs.
                    let mut box_el = el()
                        .key(format!("widget:mg-run:{}:{run_idx}", v.id))
                        .absolute(wx, wy)
                        .size(rw, rh);
                    if run_idx == 0 {
                        box_el = box_el.label(cached.a11y_label.clone());
                    }
                    if v.highlighted {
                        box_el = box_el.outline(2.0, 3.0, theme.accent);
                    }
                    for &idx in &run.atoms {
                        if let Some(placed) = route.placed.get(idx) {
                            if let Some(tok) = tokens.get(placed.token_idx) {
                                box_el = box_el.child(render_atom(tok, placed, rx, ry, v, em, ink, light_surface));
                            }
                        }
                    }
                    content_layer = content_layer.child(wire_drag(box_el, v));
                }
            }
        }
    }

    root = root.child(content_layer);

    if v.arranging && !dragging {
        for tool in arrange_controls(mg, v, &route.placed, &bounds, style) {
            root = root.child(tool);
        }
    }

    root
}
