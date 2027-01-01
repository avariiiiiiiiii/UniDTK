//! Shared optical surface chrome for every card, panel, overlay, popup, and inset well
//! (`r[theme.tokens-only]`, `r[shell.one-morph]`, `r[theme.contrast]`).
//!
//! One [`SurfaceSpec`] describes a surface's role, tint, radius and optics. The functions here
//! turn it into the theme-token-driven paint ([`paint_surface`]), the GPU glass effect slot
//! ([`glass_effect_layer`], only for shader themes and never for nested insets), and the full
//! wrapper ([`wrap_surface`]) that keeps the glass body a sibling under the clipped content.
//! Non-shader themes (Nothing Classic, Sea Glass, non-shader customs) stay on the cheap
//! tinted-card path, pixel-faithful to `card.rs`.

use rune::el::{el, El};
use rune::{Color, Pixels, Shadow};

use crate::glass_compositor::{pack_effect_data, GlassSlotParams, MARK_GLASS_LIVE, MARK_GLASS_WALLPAPER};
use crate::theme::{derived, mix_oklch, oklch_of, scaled, Theme};

/// The optical role of a surface: which theme tokens drive its wash, blur, refraction and
/// elevation, and whether it opens a GPU glass effect slot at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceRole {
    /// Resting desk tile (refracts the wallpaper mip pyramid — zero render-pass splits).
    Tile,
    /// Expanded card / container morph (refracts live UI + wallpaper; interpolates wash & blur).
    Surface,
    /// Large shell panel (side menu, Explorer — uses `surface_opacity` & `surface_blur`).
    Panel,
    /// Elevated floating popup / dropdown / context menu / toast (`layer_depth >= 1`).
    Popup,
    /// Nested well / row / bubble / sidebar / composer inside an already-glass surface:
    /// never opens a GPU glass effect slot and never blurs the backdrop (prevents alpha
    /// compounding).
    Inset,
}

/// The optical specification of one surface, entirely theme-token-driven
/// (`r[theme.tokens-only]`): no hardcoded colors, radii or blurs live in the callers.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceSpec {
    /// Which token set and glass mark this surface uses.
    pub role: SurfaceRole,
    /// The caller's tint; `Tile`/`Surface` resolve it through the theme, `Panel`/`Popup`/
    /// `Inset` take it as the exact fill color (pass `theme.panel_surface_color()` or
    /// `theme.surface_wash(tint)`).
    pub tint: Color,
    /// The corner radius in points.
    pub radius: f32,
    /// Paint the hairline border.
    pub border: bool,
    /// Paint the drop shadow.
    pub shadow: bool,
    /// Arrange mode: keeps at least a visible border so the surface stays findable while
    /// dragging.
    pub editing: bool,
    /// Optional morph wash (`0.0` = tile `glass_opacity`, `1.0` = panel `surface_opacity`).
    pub morph_wash: Option<f32>,
    /// Optional morph progress (`0.0` = tile `blur`, `1.0` = panel `surface_blur`).
    pub morph_progress: Option<f32>,
    /// Nesting stack depth (`0` = primary over desk, `1` = popup over surface, `2` = nested
    /// popup).
    pub layer_depth: u8,
    /// Multiplier for optical refraction & dispersion (`1.0` default, `0.0` for insets).
    pub refraction_scale: f32,
}

impl SurfaceSpec {
    /// A resting desk tile over the wallpaper: border and shadow on, no morph.
    pub fn tile(tint: Color, radius: f32) -> Self {
        SurfaceSpec {
            role: SurfaceRole::Tile,
            tint,
            radius,
            border: true,
            shadow: true,
            editing: false,
            morph_wash: None,
            morph_progress: None,
            layer_depth: 0,
            refraction_scale: 1.0,
        }
    }

    /// An expanded card / container morph; pass `.with_morph(wash, progress)` while it opens.
    pub fn surface(tint: Color, radius: f32) -> Self {
        SurfaceSpec { role: SurfaceRole::Surface, ..Self::tile(tint, radius) }
    }

    /// A large shell panel (side menu, Explorer).
    pub fn panel(tint: Color, radius: f32) -> Self {
        SurfaceSpec { role: SurfaceRole::Panel, ..Self::tile(tint, radius) }
    }

    /// An elevated floating popup / dropdown / context menu / toast, one layer above a surface.
    pub fn popup(tint: Color, radius: f32) -> Self {
        SurfaceSpec { role: SurfaceRole::Popup, layer_depth: 1, ..Self::tile(tint, radius) }
    }

    /// A nested well inside an already-glass surface: no shadow, no refraction, never a glass
    /// slot of its own.
    pub fn inset(tint: Color, radius: f32) -> Self {
        SurfaceSpec { role: SurfaceRole::Inset, shadow: false, refraction_scale: 0.0, ..Self::tile(tint, radius) }
    }

    /// Drives the wash and blur interpolation of an opening `Surface` morph (`0.0` = tile
    /// tokens, `1.0` = panel tokens).
    pub fn with_morph(mut self, wash: f32, progress: f32) -> Self {
        self.morph_wash = Some(wash);
        self.morph_progress = Some(progress);
        self
    }

    /// Arrange mode: ensures a visible border while dragging.
    pub fn with_editing(mut self, editing: bool) -> Self {
        self.editing = editing;
        self
    }

    pub fn with_border(mut self, border: bool) -> Self {
        self.border = border;
        self
    }

    pub fn with_shadow(mut self, shadow: bool) -> Self {
        self.shadow = shadow;
        self
    }

    /// The nesting stack depth (`0` primary, `1` popup over surface, `2` nested popup).
    pub fn with_layer_depth(mut self, depth: u8) -> Self {
        self.layer_depth = depth;
        self
    }

    /// Multiplier for optical refraction & dispersion.
    pub fn with_refraction_scale(mut self, scale: f32) -> Self {
        self.refraction_scale = scale;
        self
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// The wash alpha of a surface: the theme token for its role, interpolated across an opening
/// `Surface` morph when `morph_wash` is set.
pub fn effective_opacity(theme: &Theme, spec: &SurfaceSpec) -> f32 {
    match spec.role {
        SurfaceRole::Tile => theme.glass_opacity.clamp(0.0, 1.0),
        SurfaceRole::Surface => match spec.morph_wash {
            Some(w) => lerp(theme.glass_opacity, theme.surface_opacity, w.clamp(0.0, 1.0)),
            None => theme.surface_opacity.clamp(0.0, 1.0),
        },
        SurfaceRole::Panel => theme.surface_opacity.clamp(0.0, 1.0),
        // A floating menu stays slightly crisper than the panel under it for readability,
        // still translucent and fully token-driven (`r[theme.contrast]`).
        SurfaceRole::Popup => {
            if theme.uses_glass_shader() {
                (theme.surface_opacity + 0.08).clamp(0.0, 1.0)
            } else {
                theme.surface_opacity.clamp(0.0, 1.0)
            }
        }
        SurfaceRole::Inset => {
            if theme.uses_glass_shader() {
                0.22
            } else if theme.is_light_surface() {
                0.06
            } else {
                0.08
            }
        }
    }
}

/// The backdrop blur of a surface in points: the theme token for its role, interpolated across
/// an opening `Surface` morph when `morph_progress` is set. Insets never blur.
pub fn effective_blur(theme: &Theme, spec: &SurfaceSpec) -> f32 {
    match spec.role {
        SurfaceRole::Tile => theme.blur.max(0.0),
        SurfaceRole::Surface => match spec.morph_progress {
            Some(p) => lerp(theme.blur, theme.surface_blur, p.clamp(0.0, 1.0)),
            None => theme.surface_blur.max(0.0),
        },
        SurfaceRole::Panel | SurfaceRole::Popup => theme.surface_blur.max(0.0),
        SurfaceRole::Inset => 0.0,
    }
}

/// The opaque fill color of a surface. `Tile` resolves its tint through `card_fill_color`,
/// `Surface` through `surface_wash` (interpolated from the card fill across a morph wash),
/// and `Panel`/`Popup`/`Inset` take `spec.tint` as the exact color so callers pass
/// `theme.panel_surface_color()` or `theme.surface_wash(tint)` cleanly.
pub fn effective_fill_color(theme: &Theme, spec: &SurfaceSpec) -> Color {
    match spec.role {
        SurfaceRole::Tile => theme.card_fill_color(spec.tint),
        SurfaceRole::Surface => match spec.morph_wash {
            // `mix_oklch(a, share, b)` keeps `share` of `a`: at `w = 1.0` the surface wash, at
            // `w = 0.0` the resting card fill.
            Some(w) => mix_oklch(theme.surface_wash(spec.tint), w.clamp(0.0, 1.0), theme.card_fill_color(spec.tint)),
            None => theme.surface_wash(spec.tint),
        },
        SurfaceRole::Panel | SurfaceRole::Popup | SurfaceRole::Inset => spec.tint,
    }
}

/// The GPU glass effect slot of a surface, or `None` when the theme runs no glass shader or
/// the surface is a nested `Inset` (which never opens a slot and never blurs the backdrop, so
/// alpha never compounds inside an already-glass surface).
///
/// `Tile` refracts the wallpaper mip pyramid (`MARK_GLASS_WALLPAPER`, no backdrop copy);
/// `Surface`/`Panel`/`Popup` refract the live UI behind them (`MARK_GLASS_LIVE`, with a
/// backdrop copy and a bleed that covers the lens bevel).
pub fn glass_effect_layer(theme: &Theme, spec: &SurfaceSpec) -> Option<El> {
    if !theme.uses_glass_shader() || spec.role == SurfaceRole::Inset {
        return None;
    }
    let fill = effective_fill_color(theme, spec);
    let opacity = effective_opacity(theme, spec);
    let blur = effective_blur(theme, spec);
    let is_light = oklch_of(fill).0 >= 0.58;
    let is_live = matches!(spec.role, SurfaceRole::Surface | SurfaceRole::Panel | SurfaceRole::Popup);
    let mark = if is_live { MARK_GLASS_LIVE } else { MARK_GLASS_WALLPAPER };
    let data = pack_effect_data(GlassSlotParams {
        tint: fill,
        tint_opacity: opacity,
        blur_pt: blur,
        is_light,
        layer_depth: spec.layer_depth,
        refraction_scale: spec.refraction_scale,
    });
    let mut layer = el()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .radius(spec.radius)
        .effect(mark)
        .effect_data(data)
        .effect_applies_opacity(true)
        .effect_fallback(Color { a: opacity.max(0.62), ..fill })
        .effect_fallback_border(1.0, theme.bg_elevated.alpha(theme.border_opacity.max(0.14)));
    if is_live {
        layer = layer
            .effect_backdrop(true)
            .effect_bleed((theme.glass_bevel + blur + 2.0).min(64.0));
    }
    Some(layer)
}

/// Paints the chrome of a surface onto `element`: radius, fill or glass framing, border and
/// shadows, all from the theme tokens (`r[theme.tokens-only]`).
///
/// Shader themes paint no opaque fill here — the sibling [`glass_effect_layer`] paints the
/// refracted glass body; this keeps only the crisp hairline framing (without obscuring the
/// Fresnel rim) and the role's drop shadow. Non-shader themes take the cheap tinted-card path,
/// pixel-faithful to `card.rs` for `Tile` and the elevated-panel look for the larger roles.
/// An `Inset` is always a translucent theme-aware well with no glass shader and no outer
/// shadow.
pub fn paint_surface(element: El, theme: &Theme, spec: &SurfaceSpec) -> El {
    let mut out = element.radius(spec.radius);

    if spec.role == SurfaceRole::Inset {
        if theme.uses_glass_shader() {
            let fill = if theme.is_light_surface() {
                theme.bg_elevated.alpha(0.06)
            } else {
                Color { a: 0.24, ..theme.surface_deep }
            };
            out = out.fill(fill);
            if spec.border {
                out = out.border(1.0, theme.bg_elevated.alpha(theme.border_opacity.clamp(0.08, 0.16)));
            }
        } else {
            let alpha = if theme.is_light_surface() { 0.05 } else { 0.06 };
            out = out.fill(Color { a: alpha, ..theme.bg_elevated });
            if spec.border {
                out = out.border(1.0, theme.bg_elevated.alpha(0.08));
            }
        }
        return out;
    }

    if theme.uses_glass_shader() {
        if spec.border || spec.editing {
            let alpha = if spec.editing {
                theme.border_opacity.max(0.24)
            } else {
                (theme.border_opacity * 0.65).max(0.08)
            };
            out = out.border(1.0, theme.bg_elevated.alpha(alpha));
        }
        if spec.shadow && theme.glass_shadow > 0.0 {
            let shadow = match spec.role {
                SurfaceRole::Tile => {
                    let offset = theme.shadow_offset;
                    Shadow {
                        x: offset * 0.6,
                        y: offset,
                        blur: offset * 1.6,
                        spread: -offset * 0.2,
                        color: theme.scrim.alpha(theme.glass_shadow * 0.36),
                        inset: false,
                    }
                }
                // Panels and popups float higher above the desk, so their shadow reaches
                // deeper than a morphing surface's.
                SurfaceRole::Panel | SurfaceRole::Popup => Shadow {
                    x: 0.0,
                    y: 16.0,
                    blur: 44.0,
                    spread: 0.0,
                    color: theme.scrim.alpha(theme.glass_shadow * 0.5),
                    inset: false,
                },
                _ => Shadow {
                    x: 0.0,
                    y: 10.0,
                    blur: 28.0,
                    spread: 0.0,
                    color: theme.scrim.alpha(theme.glass_shadow * 0.36),
                    inset: false,
                },
            };
            out = out.box_shadow(shadow);
        }
        return out;
    }

    // Non-shader themes (Nothing Classic, Sea Glass, non-shader customs): the cheap tinted-card
    // path, faithful to the existing look.
    let base = effective_fill_color(theme, spec);
    let alpha = effective_opacity(theme, spec);
    out = out.fill(Color { a: alpha, ..base });
    if spec.border || spec.editing {
        match spec.role {
            SurfaceRole::Tile => {
                // The exact `card.rs` resting-tile border, hover border clear included.
                if theme.border_opacity > 0.0 || spec.editing {
                    let motion = theme.motion();
                    let transient = motion.duration(crate::motion::Token::Transient);
                    let ease = motion.tween(transient, crate::motion::STANDARD);
                    let border_alpha = if spec.editing { theme.border_opacity.max(0.14) } else { theme.border_opacity };
                    out = out
                        .border(1.0, theme.bg_elevated.alpha(border_alpha))
                        .token_motion(rune::Spring::new(transient, 0.0))
                        .hover_border(Color::TRANSPARENT)
                        .hover_motion(ease, ease);
                }
            }
            _ => {
                out = out.border(1.0, theme.bg_elevated.alpha(theme.border_opacity.max(0.10)));
            }
        }
    }
    if matches!(spec.role, SurfaceRole::Tile | SurfaceRole::Surface) && theme.glass_depth > 0.0 {
        // The exact 155° depth gradient of `card.rs`; the inner shadow belongs to the tile.
        out = out.linear_gradient(
            155f32.to_radians(),
            [
                (0.42, Color::WHITE.alpha(0.0)),
                (1.0, derived(base, -0.07, 1.5, 0.02, theme.glass_depth * 0.75)),
            ],
        );
        if spec.role == SurfaceRole::Tile {
            out = out.box_shadow(Shadow {
                x: -2.0,
                y: -3.0,
                blur: 6.0,
                spread: 0.0,
                color: derived(base, -0.2, 1.4, 0.0, theme.glass_depth * 0.45),
                inset: true,
            });
        }
    }
    if spec.role == SurfaceRole::Tile && theme.glass_rim > 0.0 {
        // The exact inset top/left rim highlights of `card.rs`.
        out = out
            .box_shadow(Shadow { x: 0.0, y: 1.5, blur: 0.0, spread: 0.0, color: Color::WHITE.alpha(theme.glass_rim * 0.9), inset: true })
            .box_shadow(Shadow { x: 1.5, y: 0.0, blur: 0.0, spread: 0.0, color: Color::WHITE.alpha(theme.glass_rim * 0.35), inset: true });
    }
    if spec.shadow {
        match spec.role {
            SurfaceRole::Tile => {
                if theme.glass_shadow > 0.0 {
                    // The exact two outer shadows of `card.rs`.
                    let offset = theme.shadow_offset;
                    out = out
                        .box_shadow(Shadow {
                            x: offset * 0.6,
                            y: offset,
                            blur: offset * 1.6,
                            spread: -offset * 0.2,
                            color: scaled(base, 0.5, 0.5, 0.0, theme.glass_shadow * 0.6),
                            inset: false,
                        })
                        .box_shadow(Shadow {
                            x: 1.0,
                            y: 2.0,
                            blur: 3.0,
                            spread: 0.0,
                            color: theme.scrim.alpha(theme.glass_shadow * 0.2),
                            inset: false,
                        });
                }
            }
            SurfaceRole::Surface | SurfaceRole::Panel | SurfaceRole::Popup => {
                out = out.box_shadow(Shadow {
                    x: 0.0,
                    y: 12.0,
                    blur: 32.0,
                    spread: 0.0,
                    color: theme.scrim.alpha(if theme.is_light_surface() { 0.16 } else { 0.42 }),
                    inset: false,
                });
            }
            SurfaceRole::Inset => {}
        }
    }
    out
}

/// Wraps `content` in the full chrome of a surface: the painted container, the GPU glass body
/// as a sibling under the clipped content (never inside the `clip_rounded`, which would cut
/// the lens bleed and the backdrop copy — `r[shell.one-morph]`), the non-shader grain overlay,
/// and the content clipped to the surface radius.
///
/// `grain` is the shell's noise texture and its point tile size; it is painted only for
/// non-shader themes with `glass_grain > 0.0` and never for insets.
pub fn wrap_surface(
    container: El,
    content: El,
    theme: &Theme,
    spec: &SurfaceSpec,
    grain: Option<(&Pixels, (f32, f32))>,
) -> El {
    let glass = glass_effect_layer(theme, spec);
    let has_glass = glass.is_some();
    let mut outer = paint_surface(container, theme, spec);
    if let Some(layer) = glass {
        outer = outer.child(layer);
    }
    let mut clipped = el().w_full().h_full().radius(spec.radius).clip_rounded(spec.radius);
    if !has_glass && !theme.uses_glass_shader() && spec.role != SurfaceRole::Inset && theme.glass_grain > 0.0 {
        if let Some((pixels, (w, h))) = grain {
            // The grain texture repeats across the whole surface, clipped by the wrapper.
            clipped = clipped.child(el().absolute(0.0, 0.0).w_full().h_full().pixels_tile(pixels, [w, h]));
        }
    }
    outer.child(clipped.child(content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_layer_opens_only_for_shader_themes_and_never_for_insets() {
        let classic = Theme::nothing_classic();
        let sea = Theme::sea_glass();
        let liquid = Theme::liquid_glass();
        assert!(!classic.uses_glass_shader());
        assert!(!sea.uses_glass_shader());
        assert!(liquid.uses_glass_shader());

        assert!(glass_effect_layer(&classic, &SurfaceSpec::tile(Color::WHITE, 16.0)).is_none());
        assert!(glass_effect_layer(&classic, &SurfaceSpec::popup(Color::WHITE, 16.0)).is_none());
        assert!(glass_effect_layer(&sea, &SurfaceSpec::tile(Color::WHITE, 20.0)).is_none());
        assert!(glass_effect_layer(&sea, &SurfaceSpec::panel(Color::WHITE, 24.0)).is_none());
        // An inset never opens a GPU glass slot, even in the optical preset.
        assert!(glass_effect_layer(&liquid, &SurfaceSpec::inset(Color::WHITE, 8.0)).is_none());

        for spec in [
            SurfaceSpec::tile(Color::WHITE, 22.0),
            SurfaceSpec::surface(Color::WHITE, 28.0),
            SurfaceSpec::panel(Color::WHITE, 28.0),
            SurfaceSpec::popup(Color::WHITE, 16.0),
        ] {
            assert!(glass_effect_layer(&liquid, &spec).is_some(), "role {:?} must open a glass slot", spec.role);
        }
    }

    #[test]
    fn morph_wash_and_progress_interpolate_smoothly_from_tile_to_panel() {
        let theme = Theme::liquid_glass();
        let mut previous_opacity = effective_opacity(&theme, &SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(0.0, 0.0));
        let mut previous_blur = effective_blur(&theme, &SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(0.0, 0.0));
        assert!((previous_opacity - theme.glass_opacity).abs() < 1e-6);
        assert!((previous_blur - theme.blur).abs() < 1e-6);

        for step in 1..=10 {
            let t = step as f32 / 10.0;
            let spec = SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(t, t);
            let opacity = effective_opacity(&theme, &spec);
            let blur = effective_blur(&theme, &spec);
            // Liquid Glass rises from the tile tokens (0.14 wash, 5 pt blur) to the panel
            // tokens (0.52 wash, 18 pt blur): smooth and monotonic all the way.
            assert!(opacity >= previous_opacity - 1e-6, "wash must not jump backwards at t={t}");
            assert!(blur >= previous_blur - 1e-6, "blur must not jump backwards at t={t}");
            assert!(opacity <= theme.surface_opacity + 1e-6 && blur <= theme.surface_blur + 1e-6);
            previous_opacity = opacity;
            previous_blur = blur;
        }

        let open = SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(1.0, 1.0);
        assert!((effective_opacity(&theme, &open) - theme.surface_opacity).abs() < 1e-6);
        assert!((effective_blur(&theme, &open) - theme.surface_blur).abs() < 1e-6);
        // The midpoint is the exact lerp of the two token pairs.
        let half = SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(0.5, 0.5);
        let mid_opacity = (theme.glass_opacity + theme.surface_opacity) / 2.0;
        let mid_blur = (theme.blur + theme.surface_blur) / 2.0;
        assert!((effective_opacity(&theme, &half) - mid_opacity).abs() < 1e-6);
        assert!((effective_blur(&theme, &half) - mid_blur).abs() < 1e-6);
        // Out-of-range morph values clamp instead of overshooting.
        let clamped = SurfaceSpec::surface(Color::WHITE, 28.0).with_morph(2.0, -1.0);
        assert!((effective_opacity(&theme, &clamped) - theme.surface_opacity).abs() < 1e-6);
        assert!((effective_blur(&theme, &clamped) - theme.blur).abs() < 1e-6);
    }

    #[test]
    fn panel_and_popup_honor_surface_tokens_in_every_preset() {
        for theme in [Theme::nothing_classic(), Theme::sea_glass(), Theme::liquid_glass()] {
            let panel = SurfaceSpec::panel(theme.panel_surface_color(), 24.0);
            assert!((effective_opacity(&theme, &panel) - theme.surface_opacity.clamp(0.0, 1.0)).abs() < 1e-6);
            assert!((effective_blur(&theme, &panel) - theme.surface_blur.max(0.0)).abs() < 1e-6);
            assert_eq!(effective_fill_color(&theme, &panel), theme.panel_surface_color());

            let popup = SurfaceSpec::popup(theme.panel_surface_color(), 16.0);
            let expected = if theme.uses_glass_shader() {
                (theme.surface_opacity + 0.08).clamp(0.0, 1.0)
            } else {
                theme.surface_opacity.clamp(0.0, 1.0)
            };
            assert!((effective_opacity(&theme, &popup) - expected).abs() < 1e-6);
            assert!((effective_blur(&theme, &popup) - theme.surface_blur.max(0.0)).abs() < 1e-6);

            // Insets never blur, in any preset.
            let inset = SurfaceSpec::inset(theme.panel_surface_color(), 8.0);
            assert_eq!(effective_blur(&theme, &inset), 0.0);
        }
    }
}

