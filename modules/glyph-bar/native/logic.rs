//! The Glyph Bar's rules, as `modules/glyph-bar/ui/widget.js` states them: which LEDs light for a
//! level, what a press, a drag and a wheel step ask the system for, and the strip's geometry.
//! Pure functions, so the page's quirks (a drag never reaches 10 %, the wheel mutes at 0) are
//! pinned by tests rather than by the drawing.

pub const SEGMENTS: usize = 10;
pub const GAP: f32 = 3.0;
pub const SIDE_DEFAULT: f32 = 10.0;
pub const SIDE_MIN: f32 = 6.0;
pub const SIDE_RESIZE_MIN: f32 = 8.0;
pub const SIDE_MAX: f32 = 64.0;
/// Recovery LED side when a stored width was corrupted past `SIDE_MAX` (matches `metadata.json` `defaultPlacement.w`).
pub const SIDE_RECOVER: f32 = 56.0;

/// The system volume as the kernel reports it (`{level, muted}`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume {
    pub level: u8,
    pub muted: bool,
}

/// What a gesture asks the kernel to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ask {
    Volume(u8),
    Mute(bool),
}

/// `glyphBarVolumeForIndex`: the level of a click on LED `index` (bottom is 0, the mute LED).
pub fn level_for_index(index: usize) -> u8 {
    if index == 0 { 0 } else { ((index + 1) * 10).min(100) as u8 }
}

/// `glyphBarLitCount`: how many LEDs light from the bottom. A level of 1-14 % lights one.
pub fn lit(volume: Volume) -> usize {
    if volume.muted || volume.level == 0 {
        0
    } else {
        (((volume.level as f32) / 10.0).round() as usize).clamp(1, SEGMENTS)
    }
}

/// The strip's height for a square side: ten squares and nine gaps.
pub fn height_for_side(side: f32) -> f32 {
    side.max(SIDE_MIN).round() * SEGMENTS as f32 + GAP * (SEGMENTS as f32 - 1.0)
}

/// The side a saved width means: a width outside 6-64 resets to 10, it is not clamped
/// (`renderGlyphBar`).
pub fn side_for_width(width: f32) -> f32 {
    let side = width.round();
    if (SIDE_MIN..=SIDE_MAX).contains(&side) { side } else { SIDE_DEFAULT }
}

/// Largest LED square side whose ten segments and nine gaps fit inside `max_h`.
pub fn max_side_for_height(max_h: f32) -> f32 {
    if !max_h.is_finite() || max_h <= 0.0 {
        return SIDE_MAX;
    }
    let fit = ((max_h - GAP * (SEGMENTS as f32 - 1.0)) / SEGMENTS as f32).floor();
    fit.clamp(SIDE_MIN, SIDE_MAX)
}

/// LED square side matching a target strip height.
pub fn side_for_height(height: f32) -> f32 {
    ((height - GAP * (SEGMENTS as f32 - 1.0)) / SEGMENTS as f32).round()
}

/// Normalizes a saved `(w, h)` for the Glyph Bar so its box always hugs the ten LED squares
/// and fits within `max_h`. Oversized corrupted saves (`w > SIDE_MAX`, e.g. from the old
/// unconstrained 64..800 resize) recover to `SIDE_RECOVER` capped to the canvas height.
pub fn normalize_size(w: f32, _h: f32, max_h: f32) -> (f32, f32) {
    let max_side = max_side_for_height(max_h);
    let rounded = w.round();
    let side = if !rounded.is_finite() || rounded < SIDE_MIN {
        SIDE_DEFAULT.min(max_side)
    } else if rounded > SIDE_MAX {
        SIDE_RECOVER.min(max_side)
    } else {
        rounded.min(max_side)
    };
    (side, height_for_side(side))
}

/// Aspect-locked arrange-mode resize matching `unidtk-core.js`: width stays `8..=max_side` and
/// height stays `10 * side + 9 * GAP` so the strip never breaks past `SIDE_MAX` or off the desk.
pub fn resize_bar(
    start: unidtk_shell::widget::Placement,
    edge: unidtk_shell::widget::Edge,
    delta: (f32, f32),
    symmetric: bool,
    canvas: (f32, f32),
) -> unidtk_shell::widget::Placement {
    use unidtk_shell::widget::{Edge, Placement};
    let k = if symmetric { 2.0 } else { 1.0 };
    let max_side = max_side_for_height(canvas.1).max(SIDE_RESIZE_MIN);
    let raw_side = match edge {
        Edge::Bottom => side_for_height(start.h + delta.1 * k),
        Edge::Top => side_for_height(start.h - delta.1 * k),
        Edge::Right => (start.w + delta.0 * k).round(),
        Edge::Left => (start.w - delta.0 * k).round(),
        Edge::Corner => {
            let dx = delta.0 * k;
            let dy = delta.1 * k;
            if dx.abs() >= dy.abs() {
                (start.w + dx).round()
            } else {
                side_for_height(start.h + dy)
            }
        }
    };
    let side = raw_side.clamp(SIDE_RESIZE_MIN, max_side);
    let new_w = side;
    let new_h = height_for_side(side);
    let dw = new_w - start.w;
    let dh = new_h - start.h;
    let (x, y) = if symmetric {
        (start.x - dw / 2.0, start.y - dh / 2.0)
    } else {
        (
            if edge == Edge::Left { start.x - dw } else { start.x },
            if edge == Edge::Top { start.y - dh } else { start.y },
        )
    };
    Placement { x, y, w: new_w, h: new_h }
}

/// `glyphBarIndexAt`: the LED under a pointer `from_bottom` points above the bar's bottom edge.
/// The pitch is the bar's height over ten, not the LED's real pitch (`side + 3`), as the page has
/// it, so the index drifts 0.3 points a LED at the default size.
pub fn index_at(from_bottom: f32, height: f32) -> usize {
    let pitch = height / SEGMENTS as f32;
    ((from_bottom / pitch).floor().max(0.0) as usize).min(SEGMENTS - 1)
}

/// A click on LED `index`: the bottom one toggles mute, the others set `(index + 1) * 10`.
pub fn press(index: usize, now: Volume) -> (Volume, Ask) {
    if index == 0 {
        let muted = !now.muted;
        (Volume { muted, ..now }, Ask::Mute(muted))
    } else {
        let level = level_for_index(index);
        (Volume { level, muted: false }, Ask::Volume(level))
    }
}

/// A drag onto LED `index`: `(index + 1) * 10`, so LED 0 is 10 %, not mute.
pub fn drag_to(index: usize) -> (Volume, Ask) {
    let level = ((index + 1) * 10) as u8;
    (Volume { level, muted: false }, Ask::Volume(level))
}

/// The volume step of `notches` of wheel travel: 10 % a notch. A touchpad's travel follows the
/// system's scroll direction (natural: the fingers moving up count as a wheel turned down), but
/// the bar is a vertical slider: fingers up is louder, so it is turned back.
pub fn step(notches: i32, touchpad: bool) -> i32 {
    notches * 10 * if touchpad { -1 } else { 1 }
}

/// `nudgeSystemVolume`: a wheel step of `delta` points. Muted, a step up unmutes at
/// `max(10, delta)` (not at the level it had), a step down does nothing; reaching 0 mutes and
/// keeps the level.
pub fn nudge(delta: i32, now: Volume) -> Option<(Volume, Ask)> {
    if now.muted && delta < 0 {
        return None;
    }
    let next = if now.muted && delta > 0 { delta.clamp(10, 100) } else { (now.level as i32 + delta).clamp(0, 100) };
    Some(if next == 0 {
        (Volume { muted: true, ..now }, Ask::Mute(true))
    } else {
        (Volume { level: next as u8, muted: false }, Ask::Volume(next as u8))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: fn(u8, bool) -> Volume = |level, muted| Volume { level, muted };

    #[test]
    fn leds_light_by_rounded_tens_and_a_low_level_still_lights_one() {
        assert_eq!(lit(V(0, false)), 0);
        assert_eq!(lit(V(1, false)), 1);
        assert_eq!(lit(V(14, false)), 1);
        assert_eq!(lit(V(15, false)), 2);
        assert_eq!(lit(V(100, false)), 10);
        assert_eq!(lit(V(70, true)), 0, "muted lights none");
    }

    #[test]
    fn a_click_sets_the_leds_ten_and_the_bottom_led_toggles_mute() {
        assert_eq!(press(1, V(50, false)), (V(20, false), Ask::Volume(20)));
        assert_eq!(press(9, V(50, true)), (V(100, false), Ask::Volume(100)));
        assert_eq!(press(0, V(50, false)), (V(50, true), Ask::Mute(true)));
        assert_eq!(press(0, V(50, true)), (V(50, false), Ask::Mute(false)));
    }

    #[test]
    fn a_drag_never_reaches_mute_and_its_lowest_mark_is_ten_percent() {
        assert_eq!(drag_to(0), (V(10, false), Ask::Volume(10)));
        assert_eq!(drag_to(9), (V(100, false), Ask::Volume(100)));
    }

    #[test]
    fn the_wheel_mutes_at_zero_and_unmutes_at_ten() {
        assert_eq!(nudge(10, V(50, false)), Some((V(60, false), Ask::Volume(60))));
        assert_eq!(nudge(10, V(95, false)), Some((V(100, false), Ask::Volume(100))));
        assert_eq!(nudge(-10, V(10, false)), Some((V(10, true), Ask::Mute(true))), "level kept, muted");
        assert_eq!(nudge(10, V(70, true)), Some((V(10, false), Ask::Volume(10))));
        assert_eq!(nudge(30, V(70, true)), Some((V(30, false), Ask::Volume(30))));
        assert_eq!(nudge(-10, V(70, true)), None);
    }

    #[test]
    fn a_touchpad_is_read_the_other_way_round_than_a_wheel() {
        assert_eq!(step(1, false), 10, "a wheel turned away from the user is louder");
        assert_eq!(step(-3, false), -30);
        assert_eq!(step(1, true), -10, "natural scrolling: fingers down is a positive notch, and quieter");
        assert_eq!(step(-2, true), 20, "fingers up is louder");
    }

    #[test]
    fn geometry_follows_the_page() {
        assert_eq!(height_for_side(10.0), 127.0);
        assert_eq!(side_for_width(56.0), 56.0);
        assert_eq!(side_for_width(70.0), SIDE_DEFAULT, "out of range resets, not clamps");
        assert_eq!(side_for_width(4.0), SIDE_DEFAULT);
        // 127 points high: the pitch is 12.7, the real LED pitch 13.
        assert_eq!(index_at(0.0, 127.0), 0);
        assert_eq!(index_at(12.6, 127.0), 0);
        assert_eq!(index_at(12.8, 127.0), 1);
        assert_eq!(index_at(500.0, 127.0), 9);
        assert_eq!(index_at(-20.0, 127.0), 0);
    }

    #[test]
    fn normalize_size_recovers_corrupted_oversized_and_fits_canvas() {
        // Legacy/corrupted 283x745 recovers to defaultPlacement 56x587 on a 664px-tall canvas.
        assert_eq!(normalize_size(283.0, 745.0, 664.0), (56.0, 587.0));
        // Valid saved widths stay intact with locked 10*side + 27 height.
        assert_eq!(normalize_size(14.0, 167.0, 664.0), (14.0, 167.0));
        assert_eq!(normalize_size(20.0, 500.0, 664.0), (20.0, 227.0));
        // 64px wide (667px tall) gently clamps to 63px (657px tall) so it fits inside 664px canvas.
        assert_eq!(normalize_size(64.0, 667.0, 664.0), (63.0, 657.0));
        // Too small resets to default 10x127.
        assert_eq!(normalize_size(3.0, 40.0, 664.0), (10.0, 127.0));
    }

    #[test]
    fn resize_locks_aspect_ratio_and_never_exceeds_canvas_or_resets_to_ten() {
        use unidtk_shell::widget::{Edge, Placement};
        let start = Placement { x: 100.0, y: 100.0, w: 14.0, h: 167.0 };
        // Dragging right by +10 grows side 14 -> 24, height 167 -> 267.
        let r = resize_bar(start, Edge::Right, (10.0, 0.0), false, (1224.0, 664.0));
        assert_eq!((r.x, r.y, r.w, r.h), (100.0, 100.0, 24.0, 267.0));
        // Dragging left by -10 grows side 14 -> 24 and keeps the right edge anchored at 114.
        let l = resize_bar(start, Edge::Left, (-10.0, 0.0), false, (1224.0, 664.0));
        assert_eq!((l.x, l.w, l.h), (90.0, 24.0, 267.0));
        // Dragging bottom by +100 grows side 14 -> 24, height -> 267.
        let b = resize_bar(start, Edge::Bottom, (0.0, 100.0), false, (1224.0, 664.0));
        assert_eq!((b.x, b.y, b.w, b.h), (100.0, 100.0, 24.0, 267.0));
        // Dragging top by -100 grows side 14 -> 24 and keeps bottom edge anchored at 267.
        let t = resize_bar(start, Edge::Top, (0.0, -100.0), false, (1224.0, 664.0));
        assert_eq!((t.y, t.w, t.h), (0.0, 24.0, 267.0));
        // Symmetric (Alt) keeps center anchored.
        let sym = resize_bar(start, Edge::Right, (5.0, 0.0), true, (1224.0, 664.0));
        assert_eq!((sym.x, sym.y, sym.w, sym.h), (95.0, 50.0, 24.0, 267.0));
        // Shrinking stops at min 8x107, never jumping to 64.
        let tiny = resize_bar(start, Edge::Bottom, (0.0, -500.0), false, (1224.0, 664.0));
        assert_eq!((tiny.w, tiny.h), (8.0, 107.0));
        // Growing hard caps at max side fitting 664px canvas (63x657), never blowing up to 283x745 or resetting to 10.
        let huge = resize_bar(start, Edge::Corner, (300.0, 800.0), false, (1224.0, 664.0));
        assert_eq!((huge.w, huge.h), (63.0, 657.0));
        assert!(huge.h <= 664.0);
    }
}
