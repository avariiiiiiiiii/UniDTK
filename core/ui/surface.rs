//! The one object-to-surface morph every widget opens with (`r[motion.clip-morph]`), as
//! `surface-manager.js` runs a container morph: the card is laid out at its surface's box from
//! the first frame, and what moves is the clip, from the tile's rectangle and radius to the
//! whole box and the surface radius.
//!
//! The shell drives it frame by frame from one progress value (`r[shell.one-morph]`), with the
//! page's curves, not a spring:
//! - open: the clip's insets and radius go from where they are to the box on `expoOut`, over
//!   `calculateDuration` of the growth;
//! - close: three keyframes on `surfaceExit` — from where the clip is, to 85 % of the way at
//!   0.8 (the radius already the tile's), to the tile at 1 — over `0.65 x T x sqrt(r)`, `r` the
//!   share of the way still to go, so a close that interrupts an open is shorter;
//! - a reversal starts the other leg from the clip as it is (`r[motion.reversal]`);
//! - the jelly wash (`syncSurfaceWash`): in over 0.3 of the leg on `expoOut`, out over the
//!   second half of the close on `surfaceExit`, each from where it is.
//!
//! The content is not faded: the page opens widgets with `suppressContentAnimation` and with
//! the body's transitions off, so the clip alone reveals and hides it.

use std::time::Instant;

use rune::el::{el, El};
use rune::Tx;

use crate::desk::Placement;
use crate::motion::{Motion, Token, EXPO_OUT, STANDARD, SURFACE_EXIT};

/// Asks for the frame after the handler that started or turned a morph. Rune runs a frame's
/// `poll` before the input queued for it, so the poll that drives a morph sees it first on a
/// later frame, and every commit here is `instant`, so nothing else keeps the window drawing: a
/// morph started without this waits for the next timer wake (the clock's second) and then lands
/// in one frame, which is a freeze on the click.
pub fn keep_frames(tx: &mut Tx) {
    tx.wake_after(std::time::Duration::ZERO);
}

/// Projects an origin rectangle into a target frame: the origin keeps its size (clamped to
/// the frame) and is moved to the frame edge nearest to where it really is. Pane transitions
/// from a sidebar row into the main pane or from a tab into the chat list start as a
/// full-size patch at that edge instead of collapsing to a zero-width/zero-height sliver.
pub fn project_origin(origin: Placement, target: Placement) -> Placement {
    let w = origin.w.clamp(1.0, target.w.max(1.0));
    let h = origin.h.clamp(1.0, target.h.max(1.0));
    let x = if origin.x + origin.w <= target.x {
        target.x
    } else if origin.x >= target.x + target.w {
        target.x + target.w - w
    } else {
        origin.x.clamp(target.x, (target.x + target.w - w).max(target.x))
    };
    let y = if origin.y + origin.h <= target.y {
        target.y
    } else if origin.y >= target.y + target.h {
        target.y + target.h - h
    } else {
        origin.y.clamp(target.y, (target.y + target.h - h).max(target.y))
    };
    Placement { x, y, w, h }
}

/// Clips `content` (laid out at `frame`'s full size) into a morph's visible window.
/// `frame` is in the parent's coordinates; the wrapper sits at the window and translates
/// the content so its layout does not move or scale while the clip opens or folds. The
/// window may extend outside `frame` (an exact-origin unfold starts at a trigger that lies
/// outside the target pane): the content still lands exactly on `frame`, so the part of the
/// window outside it paints nothing and whatever the widget draws underneath stays visible.
/// A closing surface is inert so clicks pass through or stop before its controls.
pub fn clip_el(key: impl Into<String>, frame: Placement, pose: Pose, content: El) -> El {
    let window = pose.clip.window(frame);
    // Morph windows are driven frame by frame by `Morph::pose`; their size must jump with
    // the pose, never run Rune's layout spring (which would lag or cut the clipped content).
    let mut out = el()
        .key(key.into())
        .instant_changes()
        .absolute(frame.x + window.x, frame.y + window.y)
        .size(window.w, window.h)
        .clip_rounded(pose.clip.radius)
        .opacity(pose.opacity.clamp(0.0, 1.0))
        .child(el().instant_changes().absolute(-window.x, -window.y).size(frame.w, frame.h).child(content));
    if !pose.open {
        out = out.inert();
    }
    out
}

/// Like [`clip_el`], but mounts the optical glass layer (`surface_chrome::glass_effect_layer`)
/// as an unclipped sibling underneath the rounded-clip content wrapper so `El::effect_backdrop(true)`
/// stays outside any isolated layer (`site.in_layer == false`) and refracts the live scene across
/// open, resting, and close morphs (`r[shell.one-morph]`, `r[motion.clip-morph]`).
/// When `!theme.uses_glass_shader()`, behaves identically to [`clip_el`].
pub fn clip_el_surface(
    key: impl Into<String>,
    frame: Placement,
    pose: Pose,
    theme: &crate::theme::Theme,
    spec: &crate::surface_chrome::SurfaceSpec,
    content: El,
) -> El {
    let window = pose.clip.window(frame);
    let opacity = pose.opacity.clamp(0.0, 1.0);
    let mut live_spec = *spec;
    live_spec.radius = pose.clip.radius;
    live_spec.border = false;
    let Some(fx) = crate::surface_chrome::glass_effect_layer(theme, &live_spec) else {
        return clip_el(key, frame, pose, content);
    };
    let clipped = el()
        .instant_changes()
        .absolute(0.0, 0.0)
        .size(window.w, window.h)
        .clip_rounded(pose.clip.radius)
        .opacity(opacity)
        .child(
            el().instant_changes()
                .absolute(-window.x, -window.y)
                .size(frame.w, frame.h)
                .child(content),
        );
    let mut out = el()
        .key(key.into())
        .instant_changes()
        .absolute(frame.x + window.x, frame.y + window.y)
        .size(window.w, window.h);
    if live_spec.shadow && opacity > 0.05 {
        out = crate::surface_chrome::paint_surface(out, theme, &live_spec);
    }
    out = out.child(fx.instant_changes().opacity(opacity)).child(clipped);
    if !pose.open {
        out = out.inert();
    }
    out
}

/// Framed variant of [`clip_el`] for in-surface pane unfolds (`r[shell.one-morph]`,
/// `r[motion.clip-morph]`, `r[theme.tokens-only]`).
///
/// While mid-flight (`!(pose.done && pose.open)`), the unfolding clip window carries a
/// `surface` backdrop and a fading `1 pt` rounded hairline border (`border`) following
/// `pose.clip.radius` so the incoming pane reads as a physical surface expanding cleanly over
/// the receding underlay instead of slicing text at an unframed seam. Once settled, both the
/// backdrop and hairline drop away so resting panes keep their native material and grain.
/// The backdrop preserves `surface.a`: a fully clear surface paints nothing (zero overdraw),
/// and a translucent Liquid Glass sheet (`r[theme.widget-variants]`) unfolds as glass, with a
/// slightly brighter hairline (`0.28 * rim`) so its edge reads crisply (`r[shell.one-morph]`,
/// `r[motion.clip-morph]`).
pub fn clip_el_unfold(
    key: impl Into<String>,
    frame: Placement,
    pose: Pose,
    surface: rune::Color,
    border: rune::Color,
    content: El,
) -> El {
    let window = pose.clip.window(frame);
    let active = !(pose.done && pose.open);
    let rim = (1.0 - pose.progress).clamp(0.0, 1.0);
    let mut out = el()
        .key(key.into())
        .instant_changes()
        .absolute(frame.x + window.x, frame.y + window.y)
        .size(window.w, window.h)
        .clip_rounded(pose.clip.radius)
        .opacity(pose.opacity.clamp(0.0, 1.0));
    if active && surface.a > 0.01 {
        // `fill` keeps `surface.a`: translucent glass unfolds as glass, a fully clear
        // surface skips the paint entirely (zero overdraw).
        out = out.fill(surface);
    }
    out = out.child(
        el().instant_changes()
            .absolute(-window.x, -window.y)
            .size(frame.w, frame.h)
            .child(content),
    );
    if active && rim > 0.01 {
        // A translucent sheet's edge reads crisper with a slightly brighter hairline.
        let edge = if surface.a < 0.95 { 0.28 * rim } else { 0.22 * rim };
        out = out.child(
            el().instant_changes()
                .absolute(0.0, 0.0)
                .size(window.w, window.h)
                .radius(pose.clip.radius)
                .border(1.0, border.alpha(edge))
                .inert(),
        );
    }
    if !pose.open {
        out = out.inert();
    }
    out
}

/// Dissolve scrim drawn over a previous-pane underlay while an unfold runs.
/// Uses zero offscreen GPU render targets while smoothly fading old tiles/text into `surface`
/// so old glyphs never collide harshly at the moving clip seam (`r[theme.tokens-only]`).
/// Opaque surfaces keep the exact `0.35 -> 1.0` alpha ramp across `pose.progress`; translucent
/// Liquid Glass surfaces (`r[theme.widget-variants]`) scale proportionally with a subtle floor
/// so receding text softens cleanly without flashing an opaque brick (`r[shell.one-morph]`,
/// `r[motion.clip-morph]`).
pub fn underlay_scrim(frame: Placement, pose: Pose, surface: rune::Color) -> El {
    let alpha = scrim_alpha(surface, pose.progress);
    el().instant_changes()
        .absolute(frame.x, frame.y)
        .size(frame.w, frame.h)
        .fill(surface.alpha(alpha))
        .inert()
}

/// The scrim's alpha at `progress`. `Color::alpha` sets `.a` directly, so the ramp must
/// already account for `surface.a`: opaque surfaces (`base_a == 1.0`) keep the exact
/// `0.35 -> 1.0` focus-dissolve ramp; translucent surfaces scale proportionally with a
/// subtle floor (0.16) so the dim never drops to zero and never flashes opaque.
fn scrim_alpha(surface: rune::Color, progress: f32) -> f32 {
    let base_a = surface.a.clamp(0.0, 1.0);
    let factor = (0.35 + 0.65 * progress).clamp(0.0, 1.0);
    (factor * base_a.max(0.16)).clamp(0.0, 1.0)
}

/// The clip in the box's coordinates: insets top, right, bottom, left, and the corner radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub insets: [f32; 4],
    pub radius: f32,
}

impl Clip {
    fn lerp(a: Clip, b: Clip, t: f32) -> Clip {
        let mut insets = a.insets;
        for (i, inset) in insets.iter_mut().enumerate() {
            *inset += (b.insets[i] - *inset) * t;
        }
        Clip { insets, radius: a.radius + (b.radius - a.radius) * t }
    }

    fn length(&self) -> f32 {
        self.insets.iter().map(|v| v * v).sum::<f32>().sqrt()
    }

    /// The visible window in the box's coordinates.
    pub fn window(&self, frame: Placement) -> Placement {
        let [top, right, bottom, left] = self.insets;
        Placement { x: left, y: top, w: (frame.w - left - right).max(0.0), h: (frame.h - top - bottom).max(0.0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    open: bool,
    start: Instant,
    /// Seconds.
    duration: f32,
    from: Clip,
    opacity_from: f32,
    wash_from: f32,
    wash_delay: f32,
    wash_duration: f32,
}

/// An overlay's clip is held in canvas coordinates, independently of a resizing frame.
/// Sampling that rectangle before changing either leg preserves the visible pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OverlayLeg {
    open: bool,
    start: Instant,
    duration: f32,
    from: Placement,
    radius: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Resize {
    from: Placement,
    to: Placement,
    start: Instant,
    duration: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Overlay {
    leg: OverlayLeg,
    resize: Resize,
}

fn fraction(start: Instant, duration: f32, now: Instant) -> f32 {
    if duration <= 0.0 { 1.0 } else { (now.saturating_duration_since(start).as_secs_f32() / duration).clamp(0.0, 1.0) }
}

fn interpolate(a: Placement, b: Placement, t: f32) -> Placement {
    let lerp = |x: f32, y: f32| x + (y - x) * t;
    Placement { x: lerp(a.x, b.x), y: lerp(a.y, b.y), w: lerp(a.w, b.w), h: lerp(a.h, b.h) }
}

fn overlay_clip(frame: Placement, visible: Placement, radius: f32) -> Clip {
    Clip {
        insets: [visible.y - frame.y, frame.x + frame.w - visible.x - visible.w,
            frame.y + frame.h - visible.y - visible.h, visible.x - frame.x].map(|v| v.max(0.0)),
        radius,
    }
}

/// The same clip without clamping the insets to `frame`: an exact-origin unfold's visible
/// window may lie partly or wholly outside the target box, and re-sampling it must not
/// snap those edges onto the box.
fn overlay_clip_exact(frame: Placement, visible: Placement, radius: f32) -> Clip {
    Clip {
        insets: [visible.y - frame.y, frame.x + frame.w - visible.x - visible.w,
            frame.y + frame.h - visible.y - visible.h, visible.x - frame.x],
        radius,
    }
}

fn visible_rect(frame: Placement, clip: Clip) -> Placement {
    let window = clip.window(frame);
    Placement { x: frame.x + window.x, y: frame.y + window.y, w: window.w, h: window.h }
}

fn token_duration(motion: &Motion, token: Token) -> f32 {
    if !motion.reduced && motion.scale <= 0.0 { 0.0 } else { motion.duration(token) }
}

/// One widget's surface, open or folding.
#[derive(Clone, Debug, PartialEq)]
pub struct Morph {
    pub id: String,
    /// The box on the canvas and the tile inside it, both as the open found them.
    pub frame: Placement,
    pub tile: Placement,
    /// The tile's radius and the surface's.
    pub origin_radius: f32,
    pub target_radius: f32,
    /// `calculateDuration` of this surface, in seconds.
    full: f32,
    leg: Leg,
    /// Standalone popups (menu, dropdowns, context menus) fade in on open and fade out over
    /// the last 20% of `surfaceExit` on close, matching `surface-manager.js`; card surfaces keep
    /// opacity at 1.0 (`r[motion.clip-morph]`).
    fade: bool,
    /// `None` keeps the original card-as-surface morph unchanged.
    overlay: Option<Overlay>,
    /// The closed clip is the trigger's exact rectangle, even where it lies outside `frame`
    /// (a sidebar row unfolding into the main pane, a tab pill above the list it switches).
    /// Set only by [`Morph::open_unfold`]; popups, cards and overlays keep the clamped clip.
    exact: bool,
}

/// A morph owned by one widget: an inner popup, menu, lightbox or view transition
/// (`owner`, `key`) laid out in the widget's own drawing coordinates. The shell steps it,
/// wakes frames and drops it when its close finishes; the widget draws its content clipped
/// by the pose returned from `View::morph`.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalMorph {
    pub owner: String,
    pub key: String,
    pub morph: Morph,
}

/// Where a morph is at one instant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub clip: Clip,
    /// 0 at the tile, 1 at the whole box: how far it is open, by the clip.
    pub progress: f32,
    /// Surface opacity: always `1.0` for card/overlay morphs, animated for standalone popups.
    pub opacity: f32,
    /// The jelly wash's opacity.
    pub wash: f32,
    /// The leg has run out.
    pub done: bool,
    pub open: bool,
}

impl Morph {
    /// Starts opening `id` from its tile into `frame`.
    pub fn open(id: &str, motion: &Motion, frame: Placement, tile: Placement, origin_radius: f32, target_radius: f32, now: Instant) -> Morph {
        let full = motion.surface_duration((frame.w, frame.h), (tile.w, tile.h));
        let mut morph = Morph {
            id: id.to_string(),
            frame,
            tile,
            origin_radius,
            target_radius,
            full,
            leg: Leg {
                open: false,
                start: now,
                duration: 0.0,
                from: Clip { insets: [0.0; 4], radius: 0.0 },
                opacity_from: 1.0,
                wash_from: 0.0,
                wash_delay: 0.0,
                wash_duration: 0.0,
            },
            fade: false,
            overlay: None,
            exact: false,
        };
        morph.leg.from = morph.closed();
        morph.reopen(now);
        morph
    }

    /// Starts opening a standalone popup surface (side menu, dropdown, context menu) from its
    /// trigger `origin` into `frame` (`r[motion.clip-morph]`, `r[motion.no-hardcoded-ms]`).
    /// Uses `calculateDuration`, clamps radii to half the shorter edge, clamps clip insets to
    /// `frame` so adjacent triggers have no dead zone, and fades opacity cleanly on open/close.
    pub fn open_popup(id: &str, motion: &Motion, frame: Placement, origin: Placement, origin_radius: f32, target_radius: f32, now: Instant) -> Morph {
        let full = motion.surface_duration((frame.w, frame.h), (origin.w, origin.h));
        let origin_radius = origin_radius.min(origin.w.min(origin.h) / 2.0).max(0.0);
        let target_radius = target_radius.min(frame.w.min(frame.h) / 2.0).max(0.0);
        let mut morph = Morph {
            id: id.to_string(),
            frame,
            tile: origin,
            origin_radius,
            target_radius,
            full,
            leg: Leg {
                open: false,
                start: now,
                duration: 0.0,
                from: Clip { insets: [0.0; 4], radius: 0.0 },
                opacity_from: 0.0,
                wash_from: 0.0,
                wash_delay: 0.0,
                wash_duration: 0.0,
            },
            fade: true,
            overlay: None,
            exact: false,
        };
        morph.leg.from = morph.closed();
        morph.reopen(now);
        morph
    }

    /// Starts opening a non-fading view morph (content panes, feeds, settings) from its
    /// trigger `origin` into `frame` (`r[motion.clip-morph]`). The content is laid out at the
    /// target box from the first frame and stays opaque; only the clip and radius move.
    pub fn open_view(id: &str, motion: &Motion, frame: Placement, origin: Placement, origin_radius: f32, target_radius: f32, now: Instant) -> Morph {
        let mut morph = Self::open_popup(id, motion, frame, origin, origin_radius, target_radius, now);
        morph.fade = false;
        morph.leg.opacity_from = 1.0;
        morph.leg.wash_from = 0.0;
        morph.leg.wash_delay = 0.0;
        morph.leg.wash_duration = 0.0;
        morph
    }

    /// Starts opening a pane transition that unfolds from the trigger's **exact** rectangle
    /// into `frame`, with no clamping of the origin onto the target's edges
    /// (`r[motion.clip-morph]`). Where a view morph projects an origin that lies outside
    /// `frame` (a chat row in the sidebar, a tab pill above the list, a folder tile over the
    /// pane it opens) onto the nearest edge, an unfold starts its clip window at the trigger
    /// itself: the window grows from that rectangle to the whole box, the content stays laid
    /// out at `frame` from the first frame, and the part of the window outside `frame` paints
    /// nothing, so the previous pane the widget draws underneath stays visible until covered.
    /// Opaque like [`Morph::open_view`]; reverses and retargets from the live clip
    /// (`r[motion.reversal]`).
    pub fn open_unfold(id: &str, motion: &Motion, frame: Placement, origin: Placement, origin_radius: f32, target_radius: f32, now: Instant) -> Morph {
        let mut morph = Self::open_view(id, motion, frame, origin, origin_radius, target_radius, now);
        morph.exact = true;
        morph.leg.from = morph.closed();
        morph.reopen(now);
        morph
    }

    /// Whether the closed clip is the trigger's exact rectangle, unclamped to `frame`.
    pub fn exact_origin(&self) -> bool { self.exact }

    /// Whether this morph fades its surface (popup) instead of keeping it opaque (view).
    pub fn fades(&self) -> bool { self.fade }

    /// Retargets an open morph to a new box and origin without a jump: the visible window
    /// becomes the start clip of a fresh leg to the new full box. Used when popup content
    /// grows after async data arrives (for example, message actions in Telegram).
    pub fn retarget(&mut self, motion: &Motion, frame: Placement, origin: Placement, origin_radius: f32, target_radius: f32, now: Instant) {
        if self.overlay.is_some() {
            self.reopen_overlay(frame, origin, origin_radius, motion, now);
            return;
        }
        let was_open = self.leg.open;
        let pose = self.pose(now);
        let old_frame = self.frame;
        let window = pose.clip.window(old_frame);
        let visible = Placement { x: old_frame.x + window.x, y: old_frame.y + window.y, w: window.w, h: window.h };
        let origin_radius = origin_radius.min(origin.w.min(origin.h) / 2.0).max(0.0);
        let target_radius = target_radius.min(frame.w.min(frame.h) / 2.0).max(0.0);
        self.frame = frame;
        self.tile = origin;
        self.origin_radius = origin_radius;
        self.target_radius = target_radius;
        self.full = motion.surface_duration((frame.w, frame.h), (origin.w, origin.h));
        let from = if self.exact {
            overlay_clip_exact(frame, visible, pose.clip.radius)
        } else {
            overlay_clip(frame, visible, pose.clip.radius)
        };
        if was_open {
            self.leg = Leg {
                open: true,
                start: now,
                duration: self.full,
                from,
                opacity_from: if self.fade { pose.opacity } else { 1.0 },
                wash_from: if self.fade { 0.0 } else { pose.wash },
                wash_delay: 0.0,
                wash_duration: if self.fade { 0.0 } else { 0.3 * self.full },
            };
        } else {
            // Keep the closing leg anchored to the live visible window in the new frame's
            // coordinates so an immediate `reopen(now)` turns smoothly without a jump.
            self.leg.start = now;
            self.leg.from = from;
            self.leg.opacity_from = if self.fade { pose.opacity } else { 1.0 };
            self.leg.wash_from = if self.fade { 0.0 } else { pose.wash };
        }
    }

    /// Keeps a popup or overlay morph's target and origin aligned if the canvas or trigger moved.
    pub fn sync_frame(&mut self, frame: Placement, tile: Placement) {
        self.frame = frame;
        self.tile = tile;
        if let Some(overlay) = &mut self.overlay {
            overlay.resize.from = frame;
            overlay.resize.to = frame;
            overlay.resize.duration = 0.0;
        }
    }

    /// An independent popup from a tile-local zone translated to canvas coordinates.
    /// Unlike a container morph, it leaves the card in place and uses the motion token.
    pub fn open_overlay(id: &str, motion: &Motion, frame: Placement, origin: Placement, origin_radius: f32, target_radius: f32, now: Instant) -> Morph {
        let mut morph = Self::open(id, motion, frame, origin, origin_radius, target_radius, now);
        morph.full = token_duration(motion, Token::Motion);
        morph.origin_radius = origin_radius.min(origin.w.min(origin.h) / 2.0).max(0.0);
        morph.target_radius = target_radius.min(frame.w.min(frame.h) / 2.0).max(0.0);
        morph.overlay = Some(Overlay {
            resize: Resize { from: frame, to: frame, start: now, duration: 0.0 },
            leg: OverlayLeg { open: true, start: now, duration: morph.full, from: origin, radius: morph.origin_radius },
        });
        morph
    }

    pub fn is_overlay(&self) -> bool { self.overlay.is_some() }

    /// The current frame; a container's frame never moves.
    pub fn frame_at(&self, now: Instant) -> Placement {
        self.overlay.map_or(self.frame, |overlay| {
            let resize = overlay.resize;
            interpolate(resize.from, resize.to, STANDARD.eval(fraction(resize.start, resize.duration, now)))
        })
    }

    /// Retarget an open popup from its current rectangle, on `layout`/`standard`.
    pub fn resize_overlay(&mut self, frame: Placement, motion: &Motion, now: Instant) {
        let from = self.frame_at(now);
        if let Some(overlay) = &mut self.overlay {
            if !overlay.leg.open { return; }
            overlay.resize = Resize { from, to: frame, start: now, duration: token_duration(motion, Token::Layout) };
            self.frame = frame;
        }
    }

    /// Reopen a closing popup without a visual jump, even if its size or origin changed.
    pub fn reopen_overlay(&mut self, frame: Placement, origin: Placement, origin_radius: f32, motion: &Motion, now: Instant) {
        let current_frame = self.frame_at(now);
        let pose = self.pose(now);
        let from = visible_rect(current_frame, pose.clip);
        self.tile = origin;
        self.origin_radius = origin_radius.min(origin.w.min(origin.h) / 2.0).max(0.0);
        self.full = token_duration(motion, Token::Motion);
        if let Some(overlay) = &mut self.overlay {
            overlay.leg = OverlayLeg { open: true, start: now, duration: self.full, from, radius: pose.clip.radius };
            overlay.resize = Resize { from: current_frame, to: frame, start: now, duration: token_duration(motion, Token::Layout) };
            self.frame = frame;
        }
    }

    /// The clip at the tile. Insets clamp to `frame`'s dimensions so an origin adjacent to
    /// `frame` (such as a dropdown opened 4 px below its trigger) collapses cleanly onto the
    /// adjacent edge without an invisible dead zone — unless this is an exact-origin unfold,
    /// whose clip is the trigger's rectangle even outside `frame`.
    fn closed(&self) -> Clip {
        let (f, t) = (self.frame, self.tile);
        let insets = [
            t.y - f.y,
            (f.x + f.w) - (t.x + t.w),
            (f.y + f.h) - (t.y + t.h),
            t.x - f.x,
        ];
        if self.exact {
            Clip { insets, radius: self.origin_radius }
        } else {
            Clip {
                insets: [
                    insets[0].clamp(0.0, f.h),
                    insets[1].clamp(0.0, f.w),
                    insets[2].clamp(0.0, f.h),
                    insets[3].clamp(0.0, f.w),
                ],
                radius: self.origin_radius,
            }
        }
    }

    fn full_open(&self) -> Clip {
        Clip { insets: [0.0; 4], radius: self.target_radius }
    }

    pub fn is_open(&self) -> bool {
        self.overlay.map_or(self.leg.open, |overlay| overlay.leg.open)
    }

    /// An open (again) from where the clip is now: the full `calculateDuration`, as the page
    /// opens.
    pub fn reopen(&mut self, now: Instant) {
        let pose = self.pose(now);
        self.leg = Leg {
            open: true,
            start: now,
            duration: self.full,
            from: pose.clip,
            opacity_from: if self.fade { pose.opacity } else { 1.0 },
            wash_from: if self.fade { 0.0 } else { pose.wash },
            wash_delay: 0.0,
            wash_duration: if self.fade { 0.0 } else { 0.3 * self.full },
        };
    }

    /// A close from where the clip is now.
    pub fn close(&mut self, now: Instant) {
        if self.overlay.is_some() {
            let frame = self.frame_at(now);
            let pose = self.pose(now);
            let from = visible_rect(frame, pose.clip);
            let end = overlay_clip(frame, self.tile, self.origin_radius);
            let full_distance = end.length();
            let remaining = if full_distance > 0.0 {
                (Clip { insets: std::array::from_fn(|i| end.insets[i] - pose.clip.insets[i]), radius: 0.0 }.length() / full_distance).clamp(0.0, 1.0)
            } else { 1.0 };
            let duration = ((self.full * 0.65 * remaining.sqrt()) * 1000.0).round() / 1000.0;
            let overlay = self.overlay.as_mut().unwrap();
            overlay.resize = Resize { from: frame, to: frame, start: now, duration: 0.0 };
            overlay.leg = OverlayLeg { open: false, start: now, duration, from, radius: pose.clip.radius };
            self.frame = frame;
            return;
        }
        let pose = self.pose(now);
        let end = self.closed();
        let full_distance = end.length();
        let remaining = if full_distance > 0.0 {
            (Clip { insets: std::array::from_fn(|i| end.insets[i] - pose.clip.insets[i]), radius: 0.0 }.length() / full_distance).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let duration = ((self.full * 0.65 * remaining.sqrt()) * 1000.0).round() / 1000.0;
        self.leg = Leg {
            open: false,
            start: now,
            duration,
            from: pose.clip,
            opacity_from: if self.fade { pose.opacity } else { 1.0 },
            wash_from: if self.fade { 0.0 } else { pose.wash },
            wash_delay: if self.fade { 0.0 } else { 0.5 * duration },
            wash_duration: if self.fade { 0.0 } else { 0.5 * duration },
        };
    }

    /// The pose at `now`.
    pub fn pose(&self, now: Instant) -> Pose {
        if let Some(overlay) = self.overlay {
            let frame = self.frame_at(now);
            let leg = overlay.leg;
            let t = fraction(leg.start, leg.duration, now);
            let (rect, radius) = if leg.open {
                let e = EXPO_OUT.eval(t);
                (interpolate(leg.from, frame, e), leg.radius + (self.target_radius - leg.radius) * e)
            } else {
                let e = SURFACE_EXIT.eval(t);
                let middle = interpolate(leg.from, self.tile, 0.85);
                if e <= 0.8 {
                    let p = e / 0.8;
                    (interpolate(leg.from, middle, p), leg.radius + (self.origin_radius - leg.radius) * p)
                } else {
                    (interpolate(middle, self.tile, (e - 0.8) / 0.2), self.origin_radius)
                }
            };
            let clip = overlay_clip(frame, rect, radius);
            let closed = overlay_clip(frame, self.tile, self.origin_radius).length();
            let progress = if closed > 0.0 { 1.0 - (clip.length() / closed).clamp(0.0, 1.0) } else if leg.open { 1.0 } else { 0.0 };
            let done = t >= 1.0 && fraction(overlay.resize.start, overlay.resize.duration, now) >= 1.0;
            return Pose { clip, progress, opacity: 1.0, wash: 0.0, done, open: leg.open };
        }
        let leg = self.leg;
        let elapsed = now.saturating_duration_since(leg.start).as_secs_f32();
        let t = if leg.duration > 0.0 { (elapsed / leg.duration).clamp(0.0, 1.0) } else { 1.0 };
        let (clip, opacity) = if leg.open {
            let e = EXPO_OUT.eval(t);
            let clip = Clip::lerp(leg.from, self.full_open(), e);
            let opacity = if self.fade { leg.opacity_from + (1.0 - leg.opacity_from) * e } else { 1.0 };
            (clip, opacity)
        } else {
            let end = self.closed();
            let e = SURFACE_EXIT.eval(t);
            let middle = Clip { insets: std::array::from_fn(|i| leg.from.insets[i] + (end.insets[i] - leg.from.insets[i]) * 0.85), radius: self.origin_radius };
            let clip = if e <= 0.8 { Clip::lerp(leg.from, middle, e / 0.8) } else { Clip::lerp(middle, end, (e - 0.8) / 0.2) };
            let opacity = if self.fade {
                if e <= 0.8 { leg.opacity_from } else { leg.opacity_from * (1.0 - (e - 0.8) / 0.2) }
            } else {
                1.0
            };
            (clip, opacity)
        };
        let wash = if self.fade {
            0.0
        } else {
            let wash_t = if leg.wash_duration > 0.0 { ((elapsed - leg.wash_delay) / leg.wash_duration).clamp(0.0, 1.0) } else { 1.0 };
            if leg.open {
                leg.wash_from + (1.0 - leg.wash_from) * EXPO_OUT.eval(wash_t)
            } else {
                leg.wash_from * (1.0 - SURFACE_EXIT.eval(wash_t))
            }
        };
        let closed = self.closed().length();
        let progress = if closed > 0.0 { 1.0 - (clip.length() / closed).clamp(0.0, 1.0) } else if leg.open { 1.0 } else { 0.0 };
        let done = elapsed >= leg.duration.max(leg.wash_delay + leg.wash_duration);
        Pose { clip, progress, opacity, wash, done, open: leg.open }
    }

    /// When the running leg ends.
    #[cfg(test)]
    fn ends(&self) -> Instant {
        let leg = self.leg;
        leg.start + std::time::Duration::from_secs_f32(leg.duration.max(leg.wash_delay + leg.wash_duration))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::Profile;

    fn place(x: f32, y: f32, w: f32, h: f32) -> Placement {
        Placement { x, y, w, h }
    }

    fn motion() -> Motion {
        Motion { profile: Profile::Balanced, scale: 1.0, reduced: false }
    }

    #[test]
    fn an_open_runs_from_the_tile_to_the_box_on_expo_out() {
        let now = Instant::now();
        let frame = place(100.0, 50.0, 400.0, 420.0);
        let tile = place(200.0, 100.0, 210.0, 190.0);
        let morph = Morph::open("clock", &motion(), frame, tile, 20.0, 30.0, now);
        let start = morph.pose(now);
        assert_eq!(start.clip.insets, [50.0, 90.0, 180.0, 100.0]);
        assert_eq!(start.clip.radius, 20.0);
        assert_eq!(start.progress, 0.0);
        let end = morph.pose(morph.ends());
        assert_eq!(end.clip.insets, [0.0; 4]);
        assert_eq!(end.clip.radius, 30.0);
        assert!(end.done && end.progress == 1.0 && end.wash == 1.0);
        // calculateDuration of a 190 x 230 growth: 240 + 200 * ln(1 + 2.983) / ln(17) = 338 ms.
        assert_eq!(morph.full, 0.338);
    }

    #[test]
    fn a_close_passes_85_percent_at_0_8_with_the_tiles_radius_and_lasts_by_the_way_left() {
        let now = Instant::now();
        let frame = place(0.0, 0.0, 400.0, 420.0);
        let tile = place(100.0, 100.0, 200.0, 200.0);
        let mut morph = Morph::open("c", &motion(), frame, tile, 20.0, 30.0, now);
        let opened = morph.ends();
        morph.close(opened);
        assert!((morph.leg.duration - (morph.full * 0.65 * 1000.0).round() / 1000.0).abs() < 1e-6);
        // Find the instant the eased progress reaches 0.8: the clip is 85 % of the way.
        let mut at = opened;
        while SURFACE_EXIT.eval((at - opened).as_secs_f32() / morph.leg.duration) < 0.8 {
            at += std::time::Duration::from_micros(200);
        }
        let pose = morph.pose(at);
        let closed = morph.closed();
        assert!((pose.clip.insets[0] - closed.insets[0] * 0.85).abs() < 0.5, "{pose:?}");
        assert!((pose.clip.radius - 20.0).abs() < 0.2);
        let end = morph.pose(morph.ends());
        assert_eq!(end.clip.insets, closed.insets);
        assert_eq!(end.wash, 0.0);
    }

    /// What `close_card` does on a press: starts a morph and commits `instant`, then asks for the
    /// next frame or not. The window's poll is what drives the morph.
    fn wake_after_a_press_that_starts_a_morph(ask: bool) -> Option<f64> {
        struct Desk {
            ask: bool,
            started: bool,
        }
        rune::ensure_headless_hooks();
        let mut rt = rune::Runtime::new(
            Desk { ask, started: false },
            |_: &Desk, _: &mut rune::Cx<Desk>| {
                rune::el().size(100.0, 100.0).on_press(|desk: &mut Desk, tx: &mut Tx| {
                    desk.started = true;
                    tx.instant();
                    if desk.ask {
                        keep_frames(tx);
                    }
                })
            },
            (100.0, 100.0),
            rune::Env::default(),
        );
        rt.poll = Some(|desk: &mut Desk, clock: f64, tx: &mut Tx| {
            if desk.started {
                tx.wake_at(clock);
            }
            false
        });
        rt.frame(0.016);
        rt.pointer_down(10.0, 10.0);
        rt.pointer_up(10.0, 10.0);
        rt.frame(0.016);
        rt.wake_deadline()
    }

    #[test]
    fn a_press_that_starts_a_morph_keeps_the_frames_coming() {
        // Upstream Rune now runs a follow-up `poll` after input handlers in the same frame,
        // and `keep_frames` still explicitly arms a wake as belt-and-suspenders.
        assert!(wake_after_a_press_that_starts_a_morph(false).is_some(), "post-input poll asks for the next frame");
        assert!(wake_after_a_press_that_starts_a_morph(true).is_some(), "keep_frames arms the wake that runs poll again");
    }

    #[test]
    fn a_close_that_interrupts_an_open_is_shorter_and_starts_where_the_clip_is() {
        let now = Instant::now();
        let mut morph = Morph::open("c", &motion(), place(0.0, 0.0, 400.0, 420.0), place(100.0, 100.0, 200.0, 200.0), 20.0, 30.0, now);
        let early = now + std::time::Duration::from_millis(20);
        let before = morph.pose(early);
        morph.close(early);
        assert_eq!(morph.pose(early).clip, before.clip, "a reversal does not jump");
        assert!(morph.leg.duration < morph.full * 0.65);
        morph.reopen(early);
        assert_eq!(morph.pose(early).clip, before.clip);
    }

    #[test]
    fn an_overlay_opens_from_a_zone_resizes_on_layout_and_reverses_smoothly() {
        let now = Instant::now();
        let frame = place(445.0, 205.0, 320.0, 330.0);
        let zone = place(560.0, 260.0, 90.0, 62.0);
        let mut morph = Morph::open_overlay("mp3-player", &motion(), frame, zone, 75.0, 24.0, now);
        assert!(morph.is_overlay() && morph.is_open());
        let start = morph.pose(now);
        assert_eq!(start.clip.window(frame), place(115.0, 55.0, 90.0, 62.0));
        assert_eq!(start.clip.radius, 31.0, "origin radius clamps to half the zone's shorter edge");

        let opened = now + std::time::Duration::from_millis(500);
        let end = morph.pose(opened);
        assert!(end.done && end.clip.insets == [0.0; 4] && (end.clip.radius - 24.0).abs() < 1e-4);

        let graph = place(415.0, 102.0, 380.0, 536.0);
        morph.resize_overlay(graph, &motion(), opened);
        let mid_resize = opened + std::time::Duration::from_millis(120);
        let mid_frame = morph.frame_at(mid_resize);
        assert!(mid_frame.w > 320.0 && mid_frame.w < 380.0 && mid_frame.h > 330.0 && mid_frame.h < 536.0);

        let before_close = visible_rect(mid_frame, morph.pose(mid_resize).clip);
        morph.close(mid_resize);
        assert!(!morph.is_open());
        let at_close = visible_rect(morph.frame_at(mid_resize), morph.pose(mid_resize).clip);
        assert!((at_close.w - before_close.w).abs() < 0.5 && (at_close.h - before_close.h).abs() < 0.5, "close starts from visible rect without jumping");

        let partial_close = mid_resize + std::time::Duration::from_millis(40);
        let before_reopen = visible_rect(morph.frame_at(partial_close), morph.pose(partial_close).clip);
        morph.reopen_overlay(frame, zone, 75.0, &motion(), partial_close);
        assert!(morph.is_open());
        let at_reopen = visible_rect(morph.frame_at(partial_close), morph.pose(partial_close).clip);
        assert!((at_reopen.w - before_reopen.w).abs() < 0.5 && (at_reopen.h - before_reopen.h).abs() < 0.5, "reopen preserves visible rect");
    }

    #[test]
    fn a_popup_morph_fades_in_folds_out_on_surface_exit_and_reverses_without_jump() {
        let now = Instant::now();
        let frame = place(848.0, 12.0, 420.0, 696.0);
        let button = place(1226.0, 18.0, 36.0, 36.0);
        let mut morph = Morph::open_popup("menu", &motion(), frame, button, 11.0, 24.0, now);
        let start = morph.pose(now);
        assert_eq!(start.clip.window(frame), place(378.0, 6.0, 36.0, 36.0));
        assert_eq!(start.clip.radius, 11.0);
        assert_eq!(start.opacity, 0.0);
        assert_eq!(start.wash, 0.0);

        let mid_open = now + std::time::Duration::from_millis(60);
        let mid = morph.pose(mid_open);
        assert!(mid.opacity > 0.0 && mid.opacity < 1.0 && mid.progress > 0.0 && mid.progress < 1.0);

        let opened = morph.ends();
        let at_open = morph.pose(opened);
        assert!(at_open.done && at_open.opacity == 1.0 && at_open.clip.insets == [0.0; 4]);

        // Close holds opacity until e = 0.8 then fades over 0.8..1.0.
        morph.close(opened);
        let mut at_07 = opened;
        while SURFACE_EXIT.eval((at_07 - opened).as_secs_f32() / morph.leg.duration) < 0.7 {
            at_07 += std::time::Duration::from_micros(200);
        }
        assert_eq!(morph.pose(at_07).opacity, 1.0, "opacity holds through the first 80% of surfaceExit");

        let mut at_09 = at_07;
        while SURFACE_EXIT.eval((at_09 - opened).as_secs_f32() / morph.leg.duration) < 0.9 {
            at_09 += std::time::Duration::from_micros(200);
        }
        let tail = morph.pose(at_09);
        assert!(tail.opacity > 0.3 && tail.opacity < 0.7, "tail fades linearly over 0.8..1.0: {tail:?}");

        // Mid-tail reversal preserves both clip and opacity without a jump.
        morph.reopen(at_09);
        let reversed = morph.pose(at_09);
        assert_eq!(reversed.clip, tail.clip);
        assert!((reversed.opacity - tail.opacity).abs() < 1e-5);
        assert!(morph.pose(morph.ends()).opacity == 1.0);

        // Zero motion scale completes immediately without stalling.
        let instant = Morph::open_popup("menu", &Motion { profile: Profile::Balanced, scale: 0.0, reduced: false }, frame, button, 11.0, 24.0, now);
        assert!(instant.pose(now).done && instant.pose(now).opacity == 1.0);
    }

    #[test]
    fn a_popup_below_its_trigger_clamps_insets_without_a_dead_zone() {
        let now = Instant::now();
        let trigger = place(1060.0, 220.0, 162.0, 30.0);
        let dropdown = place(1036.0, 254.0, 186.0, 280.0);
        let morph = Morph::open_popup("variant-menu", &motion(), dropdown, trigger, 9.0, 14.0, now);
        let start = morph.pose(now);
        assert_eq!(start.clip.insets, [0.0, 0.0, 280.0, 24.0]);
        assert_eq!(start.clip.window(dropdown), place(24.0, 0.0, 162.0, 0.0));
        // Any positive elapsed time immediately reveals positive height — no 4 px dead zone.
        let early = morph.pose(now + std::time::Duration::from_millis(5));
        assert!(early.clip.window(dropdown).h > 0.0, "dropdown grows immediately from top edge");
    }

    #[test]
    fn a_view_morph_stays_opaque_and_retargets_from_its_visible_box() {
        let now = Instant::now();
        let target = place(257.0, 0.0, 523.0, 620.0);
        let origin = place(257.0, 120.0, 200.0, 58.0);
        let mut morph = Morph::open_view("main", &motion(), target, origin, 9.0, 0.0, now);
        assert!(!morph.fades());
        let start = morph.pose(now);
        assert_eq!(start.opacity, 1.0);
        // Clip windows are in the target frame's local coordinates.
        assert_eq!(start.clip.window(target), place(0.0, 120.0, 200.0, 58.0));
        let mid = now + std::time::Duration::from_millis(40);
        let before = morph.pose(mid).clip.window(target);
        // Retargeting the same pane while it runs reverses from the live clip, not the start.
        let other = place(257.0, 300.0, 200.0, 58.0);
        morph.retarget(&motion(), target, other, 9.0, 0.0, mid);
        let after = morph.pose(mid).clip.window(target);
        assert!((before.w - after.w).abs() < 0.5 && (before.h - after.h).abs() < 0.5, "{before:?} vs {after:?}");
        let end = morph.pose(morph.ends());
        assert!(end.done && end.clip.insets == [0.0; 4]);
    }

    /// An unfold from a sidebar row into the main pane starts at the row's exact rectangle,
    /// not at a patch clamped onto the pane's edge (`r[motion.clip-morph]`).
    #[test]
    fn an_unfold_starts_at_the_triggers_exact_rect_even_outside_the_frame() {
        let now = Instant::now();
        let frame = place(257.0, 0.0, 523.0, 620.0);
        let row = place(5.0, 142.0, 246.0, 58.0);
        let morph = Morph::open_unfold("tg-main", &motion(), frame, row, 9.0, 0.0, now);
        assert!(morph.exact_origin() && !morph.fades());
        let start = morph.pose(now);
        assert_eq!(start.opacity, 1.0);
        // The visible window is the row itself, in canvas coordinates — left of the pane.
        assert_eq!(visible_rect(frame, start.clip), row);
        assert!(start.clip.window(frame).x < 0.0, "the window reaches outside the frame: {start:?}");
        assert_eq!(start.clip.radius, 9.0);
        assert_eq!(start.progress, 0.0);
        // A plain view morph keeps the old clamped behaviour for the same geometry: the
        // window collapses onto the pane's left edge instead of starting at the row.
        let clamped = Morph::open_view("tg-main", &motion(), frame, row, 9.0, 0.0, now);
        assert!(!clamped.exact_origin());
        let clamped_window = visible_rect(frame, clamped.pose(now).clip);
        assert_eq!(clamped_window.x, frame.x);
        assert!(clamped_window.w < row.w, "the clamped window detaches from the row: {clamped_window:?}");
    }

    #[test]
    fn an_unfold_grows_from_the_trigger_rect_to_the_whole_box_without_snap() {
        let now = Instant::now();
        let tab = place(12.0, 96.0, 70.0, 26.0);
        let list = place(0.0, 150.0, 256.0, 470.0);
        let morph = Morph::open_unfold("tg-chat-list", &motion(), list, tab, 7.0, 0.0, now);
        // The tab pill sits above the list: the window starts there, above the frame.
        assert_eq!(visible_rect(list, morph.pose(now).clip), tab);
        let mut previous = visible_rect(list, morph.pose(now).clip);
        for ms in [16, 40, 80, 160, 320] {
            let at = now + std::time::Duration::from_millis(ms);
            let window = visible_rect(list, morph.pose(at).clip);
            assert!(window.h >= previous.h - 0.01 && window.w >= previous.w - 0.01,
                "the window grows monotonically from the tab: {previous:?} -> {window:?}");
            if ms <= 80 {
                assert!(window.y < list.y, "early frames still unfold from above the list, not its edge: {window:?}");
            }
            previous = window;
        }
        let end = morph.pose(morph.ends());
        assert!(end.done && end.clip.insets == [0.0; 4]);
        assert_eq!(visible_rect(list, end.clip), list);
    }

    #[test]
    fn an_unfold_retargets_and_closes_from_its_live_clip_without_a_jump() {
        let now = Instant::now();
        let frame = place(257.0, 0.0, 523.0, 620.0);
        let row = place(5.0, 142.0, 246.0, 58.0);
        let other = place(5.0, 300.0, 246.0, 58.0);
        let mut morph = Morph::open_unfold("tg-main", &motion(), frame, row, 9.0, 0.0, now);
        let mid = now + std::time::Duration::from_millis(60);
        let before = visible_rect(frame, morph.pose(mid).clip);
        morph.retarget(&motion(), frame, other, 9.0, 0.0, mid);
        let after = visible_rect(frame, morph.pose(mid).clip);
        assert!((before.x - after.x).abs() < 0.5 && (before.y - after.y).abs() < 0.5
            && (before.w - after.w).abs() < 0.5 && (before.h - after.h).abs() < 0.5,
            "a retarget preserves the visible window: {before:?} vs {after:?}");
        assert_eq!(morph.tile, other);
        // Closing folds back into the exact trigger rect, outside the frame included.
        let opened = morph.ends();
        morph.close(opened);
        let end = morph.pose(morph.ends());
        assert!(end.done && !end.open);
        assert_eq!(visible_rect(frame, end.clip), other);
        // Zero motion scale settles in the press frame with no stuck clip.
        let instant = Morph::open_unfold("tg-main", &Motion { profile: Profile::Balanced, scale: 0.0, reduced: false }, frame, row, 9.0, 0.0, now);
        assert!(instant.pose(now).done && instant.pose(now).clip.insets == [0.0; 4]);
    }

    #[test]
    fn project_origin_starts_transitions_from_a_patch_at_the_nearest_edge() {
        let target = place(257.0, 0.0, 523.0, 620.0);
        let sidebar_row = place(5.0, 142.0, 246.0, 58.0);
        let projected = project_origin(sidebar_row, target);
        assert_eq!(projected, place(257.0, 142.0, 246.0, 58.0));
        let tab = place(12.0, 96.0, 70.0, 26.0);
        let list = place(0.0, 150.0, 256.0, 470.0);
        let projected = project_origin(tab, list);
        assert_eq!(projected, place(12.0, 150.0, 70.0, 26.0));
    }

    #[test]
    fn sync_frame_updates_overlay_resize_target() {
        let now = Instant::now();
        let old_frame = place(32.0, 74.0, 960.0, 620.0);
        let old_origin = place(224.0, 198.0, 576.0, 372.0);
        let mut morph = Morph::open_overlay("explorer", &motion(), old_frame, old_origin, 16.0, 24.0, now);
        let new_frame = place(160.0, 50.0, 960.0, 620.0);
        let new_origin = place(352.0, 174.0, 576.0, 372.0);
        morph.sync_frame(new_frame, new_origin);
        assert_eq!(morph.frame, new_frame);
        assert_eq!(morph.tile, new_origin);
        assert_eq!(morph.frame_at(now), new_frame);
    }

    #[test]
    fn retarget_while_closing_preserves_live_window_on_reopen() {
        let now = Instant::now();
        let old_frame = place(257.0, 0.0, 523.0, 620.0);
        let new_frame = place(200.0, 40.0, 640.0, 540.0);
        let old_origin = place(5.0, 142.0, 246.0, 58.0);
        let new_origin = place(5.0, 280.0, 246.0, 58.0);
        let mut morph = Morph::open_unfold("tg-main", &motion(), old_frame, old_origin, 9.0, 0.0, now);
        let t_close = now + std::time::Duration::from_millis(200);
        morph.close(t_close);
        let t_mid = t_close + std::time::Duration::from_millis(60);
        let before = visible_rect(old_frame, morph.pose(t_mid).clip);
        morph.retarget(&motion(), new_frame, new_origin, 9.0, 0.0, t_mid);
        morph.reopen(t_mid);
        let after = visible_rect(new_frame, morph.pose(t_mid).clip);
        assert!(
            (before.x - after.x).abs() < 0.5
                && (before.y - after.y).abs() < 0.5
                && (before.w - after.w).abs() < 0.5
                && (before.h - after.h).abs() < 0.5,
            "retargeting a closing unfold must not jump when reopened: {before:?} vs {after:?}"
        );
    }

    #[test]
    fn underlay_scrim_keeps_the_exact_ramp_for_opaque_surfaces() {
        let opaque = rune::Color { r: 0.1, g: 0.1, b: 0.1, a: 1.0 };
        for (progress, expected) in [(0.0f32, 0.35f32), (0.5, 0.675), (1.0, 1.0)] {
            assert!((scrim_alpha(opaque, progress) - expected).abs() < 1e-6,
                "opaque ramp changed at progress {progress}");
        }
    }

    #[test]
    fn underlay_scrim_scales_translucent_surfaces_without_flashing_opaque() {
        let glass = rune::Color { r: 0.1, g: 0.1, b: 0.1, a: 0.52 };
        let mut previous = 0.0f32;
        for step in 0..=10 {
            let progress = step as f32 / 10.0;
            let alpha = scrim_alpha(glass, progress);
            assert!(alpha > 0.0, "focus dim never drops to zero at progress {progress}");
            assert!(alpha < 1.0, "translucent glass never flashes opaque at progress {progress}");
            assert!(alpha >= previous - 1e-6, "the ramp is monotonic: {previous} -> {alpha}");
            previous = alpha;
        }
        assert!((scrim_alpha(glass, 0.0) - 0.35 * 0.52).abs() < 1e-6);
        assert!((scrim_alpha(glass, 1.0) - 0.52).abs() < 1e-6);
    }
}
