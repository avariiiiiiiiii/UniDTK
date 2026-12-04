//! Telegram's native half (`r[modules.vertical-slice]`): the dock strip and the side panel of
//! `modules/telegram/ui` on the native desk, through the shell's widget contract
//! (`unidtk_shell::widget`). The shell draws the bare card (`"chrome": "bare"`), runs the morph
//! into the panel and its nesting zone; this crate draws the strip and the panel's content.
//!
//! Stage 0 draws the strip and a placeholder panel and wires the contract's events. The chat
//! list, the thread, the composer and the media follow.

use rune::el::{el, El};
use unidtk_shell::widget::{Act, Init, Surface, SurfaceAnchor, SurfaceSize, View, Widget, WidgetType};

pub static WIDGET: WidgetType = WidgetType {
    id: "telegram",
    // The events the link subscribes to. Stage 1 adds the message stream.
    events: &["telegram-connection-state", "telegram-chat-update", "telegram-status-update"],
    make,
    settings: None,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Telegram)
}

struct Telegram;

impl Widget for Telegram {
    fn content(&self, v: &View<'_>) -> Option<El> {
        let tile = v.tile;
        // The panel fills the box; the strip stays at its tile, so the clip reveals the panel
        // while the avatar rail flies out of the strip.
        let panel = el().absolute(0.0, 0.0).size(v.frame.w, v.frame.h).fill(v.theme.bg_elevated.alpha(0.08));
        let strip = el().absolute(tile.x, tile.y).size(tile.w, tile.h).radius(v.theme.radius_strip).fill(v.theme.bg_elevated.alpha(0.16));
        Some(el().absolute(0.0, 0.0).size(v.frame.w, v.frame.h).child(panel).child(strip))
    }

    fn surface(&self, _v: &View<'_>) -> Option<Surface> {
        // The dock panel: 560 wide, as tall as the strip. A fixed box, independent of the
        // measurement probe, so the sideways anchor has a real size to place.
        Some(Surface { size: SurfaceSize::Box(560.0, 590.0), nest: None })
    }

    fn surface_anchor(&self) -> Option<SurfaceAnchor> {
        // The strip lives at the right edge of the desk; the panel grows left from it.
        Some(SurfaceAnchor::GrowLeft)
    }

    fn outside(&mut self, _act: &mut Act<'_>) -> bool {
        // The old panel does not close on an outside click; the dock strip and the header
        // button collapse it (`closeOnOutsideClick: false`).
        true
    }
}
