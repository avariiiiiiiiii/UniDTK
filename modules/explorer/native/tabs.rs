//! The tab strip's anchors for the Explorer's pane transition (`r[shell.one-morph]`,
//! `r[motion.clip-morph]`, `r[motion.reversal]`).
//!
//! Switching a tab — or opening one with `+`, or closing the active one — unfolds the center
//! pane from the trigger the user actually pressed, not from the overlay's own frame. Rune
//! reports a drawn rectangle in window points while the pane's box lives in the overlay
//! frame's coordinates, so the widget remembers where each trigger was drawn
//! (`El::on_drawn_layout_tx`) and reads it back through [`Tracked::local`] when the press
//! arrives. [`pane_origin`] hands that rectangle to the unfold unchanged: a tab pill above
//! the pane, a sidebar row beside it or a folder tile inside it starts the clip at its exact
//! drawn rect, over the previous folder view, instead of a patch projected onto the pane's
//! edge.

use std::collections::HashMap;

use unidtk_shell::widget::Placement;

use crate::view::{PICKER_BAR_H, PREVIEW_W, SIDEBAR_W, STATUS_H, TAB_BAR_H, TOOLBAR_H};

/// The shell key of the pane transition: one per widget, as `Act::open_transition` requires.
pub(crate) const PANE_KEY: &str = "explorer-pane";

/// The tab pill's corner radius, which is also the clip's origin radius.
pub(crate) const TAB_RADIUS: f32 = 9.0;

/// The tracked key of the `+` button: the new tab appears where it was pressed.
pub(crate) const TAB_ADD_KEY: &str = "tab-add";

/// The tracked key of one tab's pill, which is what a press on it anchors the pane to.
pub(crate) fn tab_key(id: u64) -> String {
    format!("tab:{id}")
}

/// The tab strip's first slot, for a press that arrives before the strip reported its layout
/// (the first frames of an opening overlay).
fn first_tab_slot() -> Placement {
    Placement { x: 12.0, y: (TAB_BAR_H - 28.0) / 2.0, w: 140.0, h: 28.0 }
}

fn drawn(rect: [f32; 4]) -> bool {
    rect.into_iter().all(f32::is_finite) && rect[2] > 0.0 && rect[3] > 0.0
}

/// The overlay root and every element that can open the pane transition, as Rune drew them in
/// window points (`[x, y, w, h]`).
#[derive(Default)]
pub(crate) struct Tracked {
    root: Option<[f32; 4]>,
    rects: HashMap<String, [f32; 4]>,
}

impl Tracked {
    /// Remembers where the overlay root was drawn; a tab's window rectangle is read against it.
    pub(crate) fn root(&mut self, rect: [f32; 4]) {
        if drawn(rect) {
            self.root = Some(rect);
        }
    }

    /// Remembers where a trigger was drawn; a report of nothing forgets it instead of keeping a
    /// position that is no longer on screen.
    pub(crate) fn track(&mut self, key: &str, rect: [f32; 4]) {
        if drawn(rect) {
            self.rects.insert(key.to_string(), rect);
        } else {
            self.rects.remove(key);
        }
    }

    /// Forgets a trigger (the tab it belonged to is gone).
    pub(crate) fn forget(&mut self, key: &str) {
        self.rects.remove(key);
    }

    /// The trigger's rectangle in the overlay frame's own coordinates, once both it and the
    /// root have been drawn.
    pub(crate) fn local(&self, key: &str) -> Option<Placement> {
        let [root_x, root_y, root_w, root_h] = self.root?;
        let [x, y, w, h] = *self.rects.get(key)?;
        if root_w < 1.0 || root_h < 1.0 {
            return None;
        }
        Some(Placement { x: x - root_x, y: y - root_y, w, h })
    }
}

/// The center pane's box inside the overlay frame: right of the sidebar, under the tab bar and
/// the toolbar, above the status bar (or the picker bar while the shell's picker is running).
pub(crate) fn pane_rect(w: f32, h: f32, show_preview: bool, picker: bool) -> Placement {
    let bottom_h = if picker { PICKER_BAR_H } else { STATUS_H };
    Placement {
        x: SIDEBAR_W,
        y: TAB_BAR_H + TOOLBAR_H,
        w: (w - SIDEBAR_W - if show_preview { PREVIEW_W } else { 0.0 }).max(240.0),
        h: (h - TAB_BAR_H - TOOLBAR_H - bottom_h).max(160.0),
    }
}

/// Where the pane's clip starts: the pressed trigger's own drawn rectangle, handed over
/// unchanged — no projection onto the pane's edges. A trigger that was never drawn starts
/// from the tab strip's first slot.
pub(crate) fn pane_origin(trigger: Option<Placement>) -> Placement {
    trigger.unwrap_or_else(first_tab_slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, Instant};

    use unidtk_shell::motion::{Motion, Profile};
    use unidtk_shell::surface::{Clip, Morph};

    fn motion() -> Motion {
        Motion { profile: Profile::Balanced, scale: 1.0, reduced: false }
    }

    fn pane() -> Placement {
        pane_rect(1120.0, 680.0, false, false)
    }

    fn tab(x: f32, w: f32) -> Placement {
        Placement { x, y: 6.0, w, h: 28.0 }
    }

    /// The same visible window, allowing for the float round-trip of a re-sampled clip.
    fn assert_same_clip(a: Clip, b: Clip, what: &str) {
        let close = |x: f32, y: f32| (x - y).abs() < 0.01;
        assert!(
            a.insets.into_iter().zip(b.insets).all(|(x, y)| close(x, y)) && close(a.radius, b.radius),
            "{what}: {a:?} vs {b:?}"
        );
    }

    #[test]
    fn a_tab_rect_is_read_in_the_overlay_frames_own_coordinates() {
        let mut tracked = Tracked::default();
        tracked.root([100.0, 40.0, 1120.0, 680.0]);
        tracked.track("tab:7", [112.0, 62.0, 96.0, 28.0]);
        assert_eq!(tracked.local("tab:7"), Some(Placement { x: 12.0, y: 22.0, w: 96.0, h: 28.0 }));
        assert_eq!(tracked.local("tab:9"), None, "an untracked tab has no anchor");
    }

    #[test]
    fn an_undrawn_or_stale_rect_never_anchors_a_transition() {
        let mut tracked = Tracked::default();
        tracked.track("tab:1", [112.0, 62.0, 96.0, 28.0]);
        assert_eq!(tracked.local("tab:1"), None, "no root report yet");
        tracked.root([0.0, 0.0, 0.0, 0.0]);
        assert_eq!(tracked.local("tab:1"), None, "a frame nobody drew");
        tracked.root([100.0, 40.0, 1120.0, 680.0]);
        tracked.track("tab:1", [f32::NAN, 62.0, 96.0, 28.0]);
        assert_eq!(tracked.local("tab:1"), None, "a non-finite report drops the anchor");
        tracked.track("tab:1", [112.0, 62.0, 0.0, 28.0]);
        assert_eq!(tracked.local("tab:1"), None, "a collapsed pill drops the anchor");
        tracked.track("tab:1", [112.0, 62.0, 96.0, 28.0]);
        tracked.forget("tab:1");
        assert_eq!(tracked.local("tab:1"), None, "a closed tab forgets its anchor");
    }

    #[test]
    fn the_pane_sits_right_of_the_sidebar_under_the_toolbar() {
        let pane = pane();
        assert_eq!(pane.x, SIDEBAR_W);
        assert_eq!(pane.y, TAB_BAR_H + TOOLBAR_H);
        assert_eq!(pane.w, 1120.0 - SIDEBAR_W);
        assert_eq!(pane.h, 680.0 - TAB_BAR_H - TOOLBAR_H - STATUS_H);

        let with_preview = pane_rect(1120.0, 680.0, true, false);
        assert_eq!(with_preview.w, 1120.0 - SIDEBAR_W - PREVIEW_W);
        assert_eq!(with_preview.h, pane.h);

        let picker = pane_rect(1120.0, 680.0, false, true);
        assert_eq!(picker.h, 680.0 - TAB_BAR_H - TOOLBAR_H - PICKER_BAR_H);
        assert!(picker.h < pane.h, "the picker bar takes room from the pane");

        let cramped = pane_rect(180.0, 120.0, true, true);
        assert!(cramped.w >= 240.0 && cramped.h >= 160.0, "a tiny frame keeps a usable pane");
    }

    #[test]
    fn a_tab_above_the_pane_starts_the_clip_at_its_own_exact_rect() {
        let target = pane();
        let pill = tab(12.0, 96.0);
        let origin = pane_origin(Some(pill));
        assert_eq!(origin, pill, "the trigger's own rect is the origin, unprojected");

        let now = Instant::now();
        let morph = Morph::open_unfold(PANE_KEY, &motion(), target, origin, TAB_RADIUS, 0.0, now);
        assert!(morph.exact_origin() && !morph.fades(), "a pane unfold is opaque and exact");
        let start = morph.pose(now);
        // The visible window is the pill itself in the overlay's coordinates — above the pane.
        let window = start.clip.window(target);
        let visible = Placement { x: target.x + window.x, y: target.y + window.y, w: window.w, h: window.h };
        assert_eq!(visible, pill);
        assert!(window.y < 0.0, "the window reaches above the pane, not clamped to its top edge");
        assert_eq!(start.clip.radius, TAB_RADIUS);
        assert_eq!(start.opacity, 1.0);
        let settled = morph.pose(now + Duration::from_secs(2));
        assert!(settled.done && settled.clip.insets == [0.0; 4] && settled.progress == 1.0);
    }

    #[test]
    fn an_unknown_trigger_anchors_to_the_tab_strips_first_slot() {
        assert_eq!(pane_origin(None), pane_origin(Some(first_tab_slot())));
        assert_eq!(pane_origin(None).w, first_tab_slot().w);
    }

    #[test]
    fn each_tab_anchors_its_own_rect() {
        let a = pane_origin(Some(tab(12.0, 96.0)));
        let b = pane_origin(Some(tab(112.0, 130.0)));
        let c = pane_origin(Some(tab(12.0, 96.0)));
        assert_ne!(a, b, "the second tab starts a different rect");
        assert_eq!(a, c, "and pressing the first tab again returns to its own");
        assert!(a.w != b.w && a.h == b.h);
    }

    #[test]
    fn a_second_press_mid_flight_turns_from_the_live_clip_without_a_jump() {
        let target = pane();
        let now = Instant::now();
        let first = pane_origin(Some(tab(12.0, 96.0)));
        let second = pane_origin(Some(tab(112.0, 130.0)));
        let third = pane_origin(Some(tab(248.0, 108.0)));
        let motion = motion();
        let mut morph = Morph::open_unfold(PANE_KEY, &motion, target, first, TAB_RADIUS, 0.0, now);

        let mid = now + Duration::from_millis(70);
        let running = morph.pose(mid);
        assert!(running.open && running.progress > 0.0 && running.progress < 1.0);

        morph.retarget(&motion, target, second, TAB_RADIUS, 0.0, mid);
        let turned = morph.pose(mid);
        assert_same_clip(turned.clip, running.clip, "the clip turns from where it is");
        assert!(turned.open);
        assert_eq!(morph.tile, second);

        let later = mid + Duration::from_millis(40);
        let running = morph.pose(later);
        assert!(running.progress > turned.progress, "it keeps unfolding towards the second tab");

        morph.retarget(&motion, target, third, TAB_RADIUS, 0.0, later);
        let turned_again = morph.pose(later);
        assert_same_clip(turned_again.clip, running.clip, "a third press turns again from the live clip");
        assert_eq!(morph.tile, third);

        let settled = morph.pose(later + Duration::from_secs(2));
        assert!(settled.done && settled.clip.insets == [0.0; 4], "and it settles on the whole pane");
        assert!(!morph.fades());
    }

    #[test]
    fn zero_motion_settles_the_pane_in_the_press_frame() {
        let target = pane();
        let now = Instant::now();
        let origin = pane_origin(Some(tab(12.0, 96.0)));
        let instant = Motion { profile: Profile::Balanced, scale: 0.0, reduced: false };
        let morph = Morph::open_unfold(PANE_KEY, &instant, target, origin, TAB_RADIUS, 0.0, now);
        let pose = morph.pose(now);
        assert!(pose.done && pose.clip.insets == [0.0; 4], "no animation leaves no stuck clip");
    }
}
