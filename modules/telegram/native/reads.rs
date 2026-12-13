//! Dwell-based Telegram read candidates, using Rune's drawn layout, never an estimated list index.
//! No RPCs here: the widget verifies account/chat, activation and the contiguous unread prefix.

use rune::{El, Live};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

const DWELL: Duration = Duration::from_millis(240);
const MAX_TRACKED_ROWS: usize = 512;
type Rect = [f32; 4];

#[derive(Default)]
pub(crate) struct ReadTracker {
    state: Rc<RefCell<State>>,
}

#[derive(Clone)]
pub(crate) struct ReadScope {
    state: Rc<RefCell<State>>,
    epoch: u64,
    enabled: bool,
}

struct Row {
    group: String,
    rect: Live<Rect>,
    ids: Vec<u64>,
}

struct State {
    epoch: u64,
    request: Option<u64>,
    enabled: bool,
    viewport: Live<Rect>,
    scroll: Option<[f32; 2]>,
    rows: HashMap<String, Row>,
    visible: HashSet<String>,
    since: BTreeMap<u64, Instant>,
    reported: HashSet<u64>,
    dirty: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            epoch: 0,
            request: None,
            enabled: false,
            viewport: Live::new([0.0; 4]),
            scroll: None,
            rows: HashMap::new(),
            visible: HashSet::new(),
            since: BTreeMap::new(),
            reported: HashSet::new(),
            dirty: false,
        }
    }
}

impl State {
    fn restart(&mut self, request: Option<u64>, enabled: bool) {
        let epoch = self.epoch.wrapping_add(1);
        *self = Self {
            request,
            enabled,
            epoch,
            ..Self::default()
        };
    }

    fn observe(&mut self, now: Instant) {
        let viewport = self.viewport.get();
        let mut visible_ids = HashSet::new();
        for row in self
            .rows
            .values()
            .filter(|row| self.visible.contains(&row.group))
        {
            if half_intersects(row.rect.get(), viewport) {
                visible_ids.extend(
                    row.ids
                        .iter()
                        .copied()
                        .filter(|id| !self.reported.contains(id)),
                );
            }
        }
        self.since.retain(|id, _| visible_ids.contains(id));
        for id in visible_ids {
            self.since.entry(id).or_insert(now);
        }
        self.dirty = false;
    }
}

impl ReadTracker {
    /// Call while composing a live thread. `request` must distinguish every new
    /// account, chat or view generation. Pass false when the panel/viewport is not
    /// fully shown: morphing, overlays, detached history, search and topics.
    pub(crate) fn scope(&self, request: u64, enabled: bool) -> ReadScope {
        let mut state = self.state.borrow_mut();
        if state.request != Some(request) {
            state.restart(Some(request), enabled);
        } else if state.enabled != enabled {
            // Rune emits on_visible_rows again only when the range/keys change.
            // Keep its observed keys across an overlay gate on the same thread.
            let visible = std::mem::take(&mut state.visible);
            state.restart(Some(request), enabled);
            state.visible = visible;
            state.dirty = enabled;
        }
        ReadScope {
            state: self.state.clone(),
            epoch: state.epoch,
            enabled,
        }
    }

    /// Reset before closing/switching, even when there won't be a subsequent view.
    pub(crate) fn reset(&self) {
        self.state.borrow_mut().restart(None, false);
    }

    pub(crate) fn wake(&self, now: Instant) -> Option<f64> {
        let state = self.state.borrow();
        if !state.enabled {
            return None;
        }
        if state.dirty {
            return Some(0.0);
        }
        state.since.values().min().map(|since| {
            DWELL
                .saturating_sub(now.saturating_duration_since(*since))
                .as_secs_f64()
        })
    }

    /// Call from `Widget::tick` only. No off-screen read can be inferred from a
    /// candidate; batch only the confirmed contiguous prefix in the caller.
    /// Returned IDs are reported at most once per scope; retain them in the
    /// caller until their preceding unread IDs have become eligible.
    pub(crate) fn take_ready(&self, request: u64, allowed: bool, now: Instant) -> Vec<String> {
        let mut state = self.state.borrow_mut();
        if state.request != Some(request) || !state.enabled {
            return Vec::new();
        }
        if !allowed {
            // Invalidate all old geometry and callbacks. A view composed after
            // focus returns will arm entirely fresh rectangles and dwell times.
            let visible = std::mem::take(&mut state.visible);
            state.restart(Some(request), false);
            state.visible = visible;
            return Vec::new();
        }
        state.observe(now);
        let ready: Vec<u64> = state
            .since
            .iter()
            .filter_map(|(&id, &since)| {
                (now.saturating_duration_since(since) >= DWELL).then_some(id)
            })
            .collect();
        for &id in &ready {
            state.reported.insert(id);
            state.since.remove(&id);
        }
        ready.into_iter().map(|id| id.to_string()).collect()
    }
}

impl ReadScope {
    fn update(&self, f: impl FnOnce(&mut State)) {
        let mut state = self.state.borrow_mut();
        if state.epoch == self.epoch {
            f(&mut state);
        }
    }

    /// Put on the actual scroll viewport, not the enclosing pane/bubble wrapper.
    pub(crate) fn viewport(&self, el: El) -> El {
        if !self.enabled {
            return el;
        }
        let rect = self.state.borrow().viewport.clone();
        let geometry = self.clone();
        let scrolling = self.clone();
        el.drawn_rect_into(&rect)
            .on_drawn_layout_tx(move |_: &mut unidtk_shell::Host, _, tx| {
                geometry.update(|state| {
                    state.since.clear();
                    state.dirty = true;
                });
                tx.live_only();
            })
            .chain_scroll_offset(move |pos| {
                scrolling.update(|state| {
                    if state.scroll != Some(pos.offset) {
                        state.scroll = Some(pos.offset);
                        // Conservative: the dwell counts only after scrolling stops.
                        state.since.clear();
                        state.dirty = true;
                    }
                });
            })
    }

    /// Give Rune the very same key as the virtual row builder, and capture the
    /// same immutable snapshot in both closures. The range is only a membership
    /// filter: actual view/bubble overlap is checked using drawn rectangles.
    pub(crate) fn rows(&self, el: El, key_at: impl Fn(usize) -> String + 'static) -> El {
        // Keep membership fresh while an overlay suppresses receipts; Rune
        // does not replay a stable range just because the gate reopens.
        let scope = self.clone();
        el.on_visible_rows(move |_: &mut unidtk_shell::Host, range: Range<usize>| {
            scope.update(|state| {
                let visible: HashSet<String> = range.map(&key_at).collect();
                if state.visible != visible {
                    state.visible = visible;
                    state.dirty |= state.enabled;
                }
            });
            false
        })
    }

    pub(crate) fn version(&self) -> u64 {
        self.epoch
    }

    /// The group key is the virtualized timeline row. An album has a separate
    /// measured rectangle for each tile; partially visible albums are not read wholesale.
    pub(crate) fn row(
        &self,
        el: El,
        group: String,
        key: String,
        ids: impl IntoIterator<Item = String>,
    ) -> El {
        if !self.enabled {
            return el;
        }
        let ids: Vec<u64> = ids
            .into_iter()
            .filter_map(|id| id.parse::<u64>().ok().filter(|&id| id > 0))
            .collect();
        let mut rect = None;
        self.update(|state| {
            if ids.is_empty() {
                if let Some(old) = state.rows.remove(&key) {
                    old.ids.iter().for_each(|id| {
                        state.since.remove(id);
                    });
                }
                return;
            }
            if state.rows.len() >= MAX_TRACKED_ROWS && !state.rows.contains_key(&key) {
                state
                    .rows
                    .retain(|_, row| state.visible.contains(&row.group));
            }
            if let Some(row) = state.rows.get_mut(&key) {
                if row.ids != ids || row.group != group {
                    row.group = group.clone();
                    row.ids.iter().for_each(|id| {
                        state.since.remove(id);
                    });
                    row.ids = ids;
                    state.dirty = true;
                }
                rect = Some(row.rect.clone());
            } else {
                let live = Live::new([0.0; 4]);
                state.rows.insert(
                    key.clone(),
                    Row {
                        group: group.clone(),
                        rect: live.clone(),
                        ids,
                    },
                );
                state.dirty |= state.visible.contains(&group);
                rect = Some(live);
            }
        });
        let Some(rect) = rect else { return el };
        let scope = self.clone();
        el.drawn_rect_into(&rect)
            .on_drawn_layout_tx(move |_: &mut unidtk_shell::Host, _, tx| {
                scope.update(|state| {
                    if !state.visible.contains(&group) {
                        return;
                    }
                    if let Some(row) = state.rows.get(&key) {
                        if row.ids.iter().any(|id| !state.reported.contains(id)) {
                            // A late thumbnail or pin/composer height change must
                            // satisfy the dwell at the new drawn position again.
                            row.ids.iter().for_each(|id| {
                                state.since.remove(id);
                            });
                            state.dirty = true;
                        }
                    }
                });
                tx.live_only();
            })
    }
}

/// For a row taller than the viewport, half the viewport is enough. Horizontally
/// the bubble must also overlap at least half the narrower of both rectangles.
fn half_intersects(row: Rect, view: Rect) -> bool {
    if !row.into_iter().chain(view).all(f32::is_finite)
        || row[2] <= 0.0
        || row[3] <= 0.0
        || view[2] <= 0.0
        || view[3] <= 0.0
    {
        return false;
    }
    let overlap = |i: usize| (row[i] + row[i + 2]).min(view[i] + view[i + 2]) - row[i].max(view[i]);
    overlap(0) >= 0.5 * row[2].min(view[2]) && overlap(1) >= 0.5 * row[3].min(view[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exposed(tracker: &ReadTracker, request: u64, rect: Rect) -> ReadScope {
        let scope = tracker.scope(request, true);
        scope.update(|s| {
            s.viewport.set([0.0, 0.0, 200.0, 100.0]);
            s.rows.insert(
                "bubble".into(),
                Row {
                    group: "bubble".into(),
                    rect: Live::new(rect),
                    ids: vec![5, 6],
                },
            );
            s.visible.insert("bubble".into());
            s.dirty = true;
        });
        scope
    }

    #[test]
    fn waits_for_real_visibility_and_yields_candidates_only_once() {
        let tracker = ReadTracker::default();
        let now = Instant::now();
        let scope = exposed(&tracker, 1, [0.0, 81.0, 70.0, 40.0]);
        assert!(tracker.take_ready(1, true, now).is_empty());
        assert_eq!(tracker.wake(now), None);
        scope.update(|s| {
            s.rows["bubble"].rect.set([0.0, 80.0, 70.0, 40.0]);
            s.dirty = true;
        });
        assert!(tracker.take_ready(1, true, now).is_empty());
        assert!(tracker
            .take_ready(1, true, now + Duration::from_millis(239))
            .is_empty());
        assert_eq!(tracker.take_ready(1, true, now + DWELL), ["5", "6"]);
        assert!(tracker.take_ready(1, true, now + DWELL * 2).is_empty());
        assert_eq!(tracker.wake(now), None);
    }

    #[test]
    fn offscreen_tiles_are_excluded_even_when_their_album_is_in_the_visible_range() {
        let tracker = ReadTracker::default();
        let now = Instant::now();
        let scope = exposed(&tracker, 8, [0.0, 0.0, 75.0, 75.0]);
        scope.update(|s| {
            s.rows.insert(
                "hidden-tile".into(),
                Row {
                    group: "bubble".into(),
                    rect: Live::new([0.0, 103.0, 75.0, 75.0]),
                    ids: vec![7],
                },
            );
        });
        assert!(tracker.take_ready(8, true, now).is_empty());
        assert_eq!(tracker.take_ready(8, true, now + DWELL), ["5", "6"]);
    }

    #[test]
    fn rejects_stale_scope_and_rapidly_hidden_bubbles() {
        let tracker = ReadTracker::default();
        let now = Instant::now();
        let stale = exposed(&tracker, 4, [0.0, 0.0, 120.0, 90.0]);
        assert!(tracker.take_ready(4, true, now).is_empty());
        assert!(tracker.take_ready(4, false, now + DWELL).is_empty());
        let next = exposed(&tracker, 5, [0.0, 0.0, 120.0, 90.0]);
        stale.update(|_| panic!("old callbacks must not affect a new route"));
        assert!(tracker.take_ready(5, true, now).is_empty());
        next.update(|s| {
            s.visible.clear();
            s.dirty = true;
        });
        assert!(tracker.take_ready(5, true, now + DWELL).is_empty());
        assert_eq!(tracker.wake(now), None);
        assert!(tracker.take_ready(4, true, now + DWELL).is_empty());
        tracker.reset();
        next.update(|_| panic!("closed views cannot re-arm callbacks"));
    }

    #[test]
    fn tests_the_scroll_viewport_edges_not_the_whole_window() {
        let viewport = [10.0, 50.0, 180.0, 100.0];
        assert!(!half_intersects([20.0, -30.0, 140.0, 120.0], viewport));
        assert!(half_intersects([20.0, -50.0, 140.0, 400.0], viewport));
        assert!(!half_intersects([185.0, 70.0, 15.0, 40.0], viewport));
        assert!(!half_intersects([f32::NAN, 70.0, 15.0, 40.0], viewport));
    }
}
