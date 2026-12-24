//! Telegram context menus live in the widget's surface, not in OS pixels.
use rune::{Live, PointerEvent, Tx};
use std::ops::Range;

const EDGE: f32 = 6.0;
const GAP: f32 = 3.0;

pub(crate) struct MenuState {
    /// Set on the panel root with `drawn_rect_into`. Rune reports window points
    /// after ancestor scale and animation; no Win32 DPI conversion is needed.
    pub(crate) drawn: Live<[f32; 4]>,
    point: Option<(f32, f32)>,
    /// Last secondary-press point in panel-local points (for popup origins).
    local_point: Option<(f32, f32)>,
    /// Window rectangles of clickable elements that open popups or pane transitions.
    rects: std::collections::HashMap<String, [f32; 4]>,
    fragment: Option<Fragment>,
}

struct Fragment {
    message_id: String,
    text: String,
    bytes: Range<usize>,
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            drawn: Live::new([0.0; 4]),
            point: None,
            local_point: None,
            rects: std::collections::HashMap::new(),
            fragment: None,
        }
    }
}

impl MenuState {
    pub(crate) fn capture(&mut self, pt: PointerEvent, tx: &mut Tx, message_id: Option<&str>) {
        let [dx, dy, dw, dh] = self.drawn.get();
        self.local_point = if [dx, dy, dw, dh, pt.window_x, pt.window_y].into_iter().all(f32::is_finite) && dw >= 1.0 && dh >= 1.0 {
            Some(((pt.window_x - dx).clamp(0.0, dw), (pt.window_y - dy).clamp(0.0, dh)))
        } else {
            None
        };
        self.point = relative_point(self.drawn.get(), (pt.window_x, pt.window_y));
        self.fragment = message_id.and_then(|id| {
            let key = format!("telegram-text:{id}");
            let part = tx
                .text_selection()?
                .texts()
                .iter()
                .find(|t| t.key() == Some(key.as_str()) && t.is_selected())?;
            Fragment::capture(id, part.text(), part.range())
        });
    }

    pub(crate) fn position(
        &self,
        frame_w: f32,
        frame_h: f32,
        menu_w: f32,
        menu_h: f32,
        fallback: (f32, f32),
    ) -> (f32, f32) {
        let w = extent(frame_w);
        let h = extent(frame_h);
        let anchor = self.point.map(|(x, y)| (x * w, y * h));
        (
            menu_axis(w, menu_w, anchor.map(|p| p.0), fallback.0),
            menu_axis(h, menu_h, anchor.map(|p| p.1), fallback.1),
        )
    }

    pub(crate) fn selected_for(&self, id: &str) -> Option<&str> {
        let fragment = self.fragment_for(id)?;
        Some(fragment.text.as_str())
    }

    /// The original UTF-8 byte range, for computing a TDLib UTF-16 quote offset.
    pub(crate) fn selected_range_for(&self, id: &str) -> Option<Range<usize>> {
        Some(self.fragment_for(id)?.bytes.clone())
    }

    fn fragment_for(&self, id: &str) -> Option<&Fragment> {
        self.fragment.as_ref().filter(|part| part.message_id == id)
    }

    /// Call when opening a non-pointer menu or switching conversation.
    /// Keep the live panel rect and tracked element rects: wiping them would invalidate
    /// the next click if the panel hasn't moved in between.
    pub(crate) fn clear(&mut self) {
        self.point = None;
        self.local_point = None;
        self.fragment = None;
    }

    /// Remembers where an element was drawn in window points; local coordinates are
    /// derived against the panel's live drawn rect when a popup opens.
    pub(crate) fn track(&mut self, key: &str, rect: [f32; 4]) {
        if rect.into_iter().all(f32::is_finite) && rect[2] > 0.0 && rect[3] > 0.0 {
            self.rects.insert(key.to_string(), rect);
        }
    }

    /// Forgets one tracked element rectangle (its view is not the current trigger).
    pub(crate) fn forget(&mut self, key: &str) {
        self.rects.remove(key);
    }

    /// Local panel coordinates of a tracked element.
    pub(crate) fn local_rect(&self, key: &str) -> Option<unidtk_shell::widget::Placement> {
        let r = self.rects.get(key)?;
        let [dx, dy, dw, dh] = self.drawn.get();
        if !dw.is_finite() || !dh.is_finite() || dw < 1.0 || dh < 1.0 { return None; }
        Some(unidtk_shell::widget::Placement { x: r[0] - dx, y: r[1] - dy, w: r[2], h: r[3] })
    }

    pub(crate) fn local_rect_or(&self, key: &str, fallback: unidtk_shell::widget::Placement) -> unidtk_shell::widget::Placement {
        self.local_rect(key).unwrap_or(fallback)
    }

    /// A small rectangle around the last secondary-press point, in panel-local points.
    pub(crate) fn point_origin(&self, size: f32) -> unidtk_shell::widget::Placement {
        let (x, y) = self.local_point
            .or_else(|| self.point.map(|(fx, fy)| (fx * crate::PANEL_W, fy * crate::PANEL_H)))
            .unwrap_or((crate::PANEL_W - 40.0, 48.0));
        unidtk_shell::widget::Placement { x: x - size * 0.5, y: y - size * 0.5, w: size, h: size }
    }

}

impl Fragment {
    fn capture(message_id: &str, text: &str, bytes: Range<usize>) -> Option<Self> {
        (!bytes.is_empty() && !text.is_empty()).then(|| Self {
            message_id: message_id.to_owned(),
            text: text.to_owned(),
            bytes,
        })
    }
}

/// Keep fractions of the drawn panel's width/height, not row-local `x,y`.
/// The layout width is already the final width during the opening morph.
fn relative_point([x, y, w, h]: [f32; 4], (px, py): (f32, f32)) -> Option<(f32, f32)> {
    if ![x, y, w, h, px, py].into_iter().all(f32::is_finite) || w < 1.0 || h < 1.0 {
        return None;
    }
    let dx = ((px - x) / w).clamp(0.0, 1.0);
    let dy = ((py - y) / h).clamp(0.0, 1.0);
    Some((dx, dy))
}

fn extent(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn menu_axis(frame: f32, menu: f32, anchor: Option<f32>, fallback: f32) -> f32 {
    let room = (frame - extent(menu)).max(0.0);
    let edge = EDGE.min(room * 0.5);
    let hi = room - edge;
    let pos = match anchor {
        Some(p) if p + GAP <= hi => p + GAP,
        Some(p) if p - GAP - extent(menu) >= edge => p - GAP - extent(menu),
        Some(p) => p + GAP,
        None if fallback.is_finite() => fallback,
        None => edge,
    };
    pos.clamp(edge, hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_scaled_panel_and_row_local_click_do_not_displace_menu() {
        let mut menu = MenuState::default();
        menu.point = relative_point([120.0, 80.0, 390.0, 310.0], (315.0, 235.0));
        assert_eq!(
            menu.position(780.0, 620.0, 232.0, 296.0, (0.0, 0.0)),
            (393.0, 313.0)
        );
    }

    #[test]
    fn corner_menu_flips_inside_the_surface_and_fallback_stays_bounded() {
        let mut menu = MenuState::default();
        menu.point = Some((1.0, 1.0));
        assert_eq!(
            menu.position(780.0, 620.0, 232.0, 290.0, (0.0, 0.0)),
            (542.0, 324.0)
        );
        menu.clear();
        assert_eq!(
            menu.position(780.0, 620.0, 232.0, 290.0, (1200.0, -9.0)),
            (542.0, 6.0)
        );
        assert_eq!(
            menu.position(100.0, 50.0, 232.0, 290.0, (7.0, 5.0)),
            (0.0, 0.0)
        );
        assert!(relative_point([0.0, 0.0, f32::NAN, 1.0], (0.0, 0.0)).is_none());
    }

    #[test]
    fn fragment_is_scoped_to_the_clicked_message_and_clears_with_the_menu() {
        let mut menu = MenuState::default();
        let original = "A🔧 тест";
        let bytes = 6..original.len();
        menu.fragment = Fragment::capture("target", &original[bytes.clone()], bytes.clone());
        assert_eq!(menu.selected_for("target"), Some("тест"));
        assert_eq!(menu.selected_range_for("target"), Some(bytes));
        assert!(menu.selected_for("other").is_none());
        assert!(Fragment::capture("target", "", 0..0).is_none());
        menu.drawn.set([120.0, 80.0, 390.0, 310.0]);
        menu.clear();
        assert!(menu.selected_for("target").is_none());
        assert_eq!(menu.drawn.get(), [120.0, 80.0, 390.0, 310.0]);
    }
}
