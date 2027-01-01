//! Circular music player card and its unclipped decorations (`tile_decor`):
//! progress ring (`Live<[f32; 2]>`), cover art + accent dot, 5 circular touch zones,
//! 3 audio-reactive arcs (`Live<f32>` scale & opacity), title pill, and AI DJ badge.

use rune::el::{col, el, row, text, El};
use rune::{Color, LineCap, Shadow, Shape, SurfaceFit, TextStyle};
use unidtk_ui::widget::{Placement, Theme, View};

use crate::logic::{arc_point, format_title, volume_toast, ARCS, ARC_RADIUS, RING_RADIUS};
use crate::{Player, PlayerChrome, ZoneFlash};

fn shadow(x: f32, y: f32, blur: f32, spread: f32, color: Color, inset: bool) -> Shadow {
    Shadow { x, y, blur, spread, color, inset }
}

/// Builds a circular polyline starting at 12 o'clock (`0°`) moving clockwise to `360°`.
fn ring_points(cx: f32, cy: f32, r: f32, segments: usize) -> Vec<[f32; 2]> {
    (0..=segments)
        .map(|i| {
            let angle = (i as f32 / segments as f32) * 360.0;
            let (x, y) = arc_point(cx, cy, r, angle);
            [x, y]
        })
        .collect()
}

/// Builds a polyline for one audio arc between `start_deg` and `end_deg` (clockwise from top).
fn arc_points(cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32, segments: usize) -> Vec<[f32; 2]> {
    (0..=segments)
        .map(|i| {
            let t = i as f32 / segments as f32;
            let (x, y) = arc_point(cx, cy, r, start_deg + (end_deg - start_deg) * t);
            [x, y]
        })
        .collect()
}

/// Tile-local rectangle of the top touch zone (Library trigger).
pub fn top_zone_rect(tile: Placement) -> Placement {
    Placement {
        x: tile.w * (2.0 / 7.0),
        y: 0.0,
        w: tile.w * (3.0 / 7.0),
        h: tile.h * (2.0 / 7.0),
    }
}

/// Tile-local rectangle of the bottom touch zone (Settings trigger).
pub fn bottom_zone_rect(tile: Placement) -> Placement {
    Placement {
        x: tile.w * (2.0 / 7.0),
        y: tile.h * (5.0 / 7.0),
        w: tile.w * (3.0 / 7.0),
        h: tile.h * (2.0 / 7.0),
    }
}

/// Draws the card interior inside the card chrome: progress ring, circular cover art,
/// center accent dot, error line, and the 5 circular touch zones.
pub fn content(player: &Player, v: &View<'_>) -> El {
    let theme = v.theme;
    let has_backdrop = player.chrome != PlayerChrome::Bare;
    let (w, h) = (v.tile.w, v.tile.h);
    let side = w.min(h);
    let cx = w / 2.0;
    let cy = h / 2.0;
    let unit = (side / 100.0).max(0.5);

    // Progress ring (background track + Live-trimmed foreground stroke starting at 12 o'clock).
    let ring_r = RING_RADIUS * unit;
    let ring_pts = ring_points(cx, cy, ring_r, 72);
    let bg_ring = Shape::new().stroke_with(
        ring_pts.clone(),
        true,
        2.0 * unit,
        LineCap::Butt,
        v.ink.alpha(if has_backdrop { 0.2 } else { 0.1 }),
    );
    let fg_ring = Shape::new().stroke_with(
        ring_pts,
        false,
        2.5 * unit,
        LineCap::Butt,
        v.ink,
    );

    // Circular cover art: `padding: 30px; width: 72%; height: 72%` in `mp3-player.css`.
    let inner_side = (side - 60.0).max(side * 0.55);
    let cover_d = (inner_side * 0.72).max(36.0);
    let cover_r = cover_d / 2.0;
    let mut cover_box = el()
        .absolute(cx - cover_r, cy - cover_r)
        .size(cover_d, cover_d)
        .radius(cover_r)
        .clip_rounded(cover_r)
        .fill(theme.bg_base.alpha(theme.glass_opacity * 0.5))
        .border(2.0, v.ink.alpha(0.45));
    if !has_backdrop {
        cover_box = cover_box
            .box_shadow(shadow(0.0, 0.0, 0.0, 6.0, theme.scrim.alpha(0.6), false))
            .box_shadow(shadow(0.0, 16.0, 50.0, 0.0, theme.scrim.alpha(0.8), false));
    }
    if let Some(track_id) = player.playback.track_id() {
        if let Some(path) = player.covers.track_path(track_id) {
            if let Some(img) = v.image_file_fit(path, [cover_d, cover_d], SurfaceFit::Fill) {
                if img.error().is_none() {
                    cover_box = cover_box.child(
                        el().absolute(0.0, 0.0)
                            .size(cover_d, cover_d)
                            .pixels_fit(img.pixels(), SurfaceFit::Fill),
                    );
                }
            }
        }
    }

    // Center 6 px accent dot.
    let dot = el()
        .absolute(cx - 3.0, cy - 3.0)
        .size(6.0, 6.0)
        .radius(3.0)
        .fill(theme.accent);

    let mut container = el()
        .absolute(v.tile.x, v.tile.y)
        .size(w, h)
        .child(el().absolute(0.0, 0.0).size(w, h).shape(bg_ring))
        .child(
            el().key(format!("mp3-ring:{}", v.id))
                .absolute(0.0, 0.0)
                .size(w, h)
                .shape(fg_ring)
                .live_trim(&player.ring_trim),
        )
        .child(cover_box)
        .child(dot);

    // Surface mpv/player error inside the bottom of the disc.
    if let Some(err) = player.playback.last_error() {
        let style = TextStyle::new(8.0, 500.0).family(Theme::family(theme.font_body)).lh_normal();
        container = container.child(
            row()
                .absolute(8.0, (h - 16.0).max(0.0))
                .w((w - 16.0).max(0.0))
                .justify_center()
                .child(
                    text(err.to_string())
                        .font(style)
                        .color(theme.status_error.alpha(0.95))
                        .single_line()
                        .truncate(),
                ),
        );
    }

    // 5 invisible circular-clipped touch zones (disabled while arrange mode moves the card).
    if !v.arranging {
        let flash_fill = |zone: ZoneFlash| {
            if player.is_zone_flashing(zone) {
                theme.bg_elevated.alpha(0.2)
            } else {
                Color::TRANSPARENT
            }
        };
        let active_press = theme.bg_elevated.alpha(0.08);
        let tile = v.tile;

        let zone_prev = el()
            .key(format!("hit:mp3-prev:{}", v.id))
            .label("Предыдущий трек")
            .grow(1.0)
            .h_full()
            .fill(flash_fill(ZoneFlash::Prev))
            .press(active_press)
            .on_press(v.on::<Player>(|p, act| p.press_prev(act)));

        let zone_top = el()
            .key(format!("hit:mp3-library:{}", v.id))
            .label("Библиотека плейлистов")
            .grow(1.0)
            .w_full()
            .on_press(v.on::<Player>(move |p, act| p.toggle_library(top_zone_rect(tile), act)));

        let zone_play = el()
            .key(format!("hit:mp3-play:{}", v.id))
            .label("Воспроизведение / пауза")
            .grow(1.5)
            .w_full()
            .fill(flash_fill(ZoneFlash::Play))
            .press(active_press)
            .on_press(v.on::<Player>(|p, act| p.press_play(act)));

        let zone_bottom = el()
            .key(format!("hit:mp3-settings:{}", v.id))
            .label("Настройки плеера")
            .grow(1.0)
            .w_full()
            .on_press(v.on::<Player>(move |p, act| p.toggle_settings(bottom_zone_rect(tile), act)));

        let zone_next = el()
            .key(format!("hit:mp3-next:{}", v.id))
            .label("Следующий трек")
            .grow(1.0)
            .h_full()
            .fill(flash_fill(ZoneFlash::Next))
            .press(active_press)
            .on_press(v.on::<Player>(|p, act| p.press_next(act)));

        let middle = col().grow(1.5).h_full().child(zone_top).child(zone_play).child(zone_bottom);
        let zone_clip = if player.chrome == PlayerChrome::Card { theme.radius_card } else { side / 2.0 };
        let zones = row()
            .absolute(0.0, 0.0)
            .size(w, h)
            .clip_rounded(zone_clip)
            .child(zone_prev)
            .child(middle)
            .child(zone_next);
        container = container.child(zones);
    }

    el().absolute(0.0, 0.0).size(v.frame.w, v.frame.h).child(container)
}

/// Unclipped card decorations drawn in tile coordinates: the three `Live`-driven audio arcs,
/// the floating title/volume pill below the disc, and the AI DJ indicator above the disc.
/// Every element extending outside the tile carries a `card:` key so `SetWindowRgn` includes it.
pub fn tile_decor(player: &Player, v: &View<'_>) -> El {
    let theme = v.theme;
    let light = theme.is_light_surface();
    let (w, h) = (v.tile.w, v.tile.h);
    let side = w.min(h);
    let unit = (side / 100.0).max(0.5);
    let pad = (side * 0.10).ceil();
    let (box_w, box_h) = (w + 2.0 * pad, h + 2.0 * pad);
    let (cx, cy) = (box_w / 2.0, box_h / 2.0);
    let arc_r = ARC_RADIUS * unit;
    let stroke_w = 3.2 * unit;

    let mut decor = el().absolute(0.0, 0.0).size(w, h);

    // 3 audio-reactive arcs: opaque color inside `Shape` so stroke joints never double-blend;
    // opacity and scale update directly through `Live<f32>` without rebuilding `view()`.
    // A single static, unscaled `card:` wrapper covers the maximum 1.09x arc extent so
    // `live_scale` never changes the keyed region or triggers Win32 `SetWindowRgn` per frame.
    let mut arcs_box = el()
        .key(format!("card:mp3-arcs:{}", v.id))
        .absolute(-pad, -pad)
        .size(box_w, box_h);
    for (i, &(start, end)) in ARCS.iter().enumerate() {
        let pts = arc_points(cx, cy, arc_r, start, end, 28);
        let arc_shape = Shape::new().stroke_with(pts, false, stroke_w, LineCap::Round, v.ink);
        arcs_box = arcs_box.child(
            el().key(format!("mp3-arc-{i}:{}", v.id))
                .absolute(0.0, 0.0)
                .size(box_w, box_h)
                .shape(arc_shape)
                .live_scale(&player.arc_scale[i])
                .live_opacity(&player.arc_opacity[i]),
        );
    }
    decor = decor.child(arcs_box);

    // Floating title / volume pill (`bottom: -32px`, `max-width: 170px`).
    let title_text = if let Some(vol) = player.active_volume_toast() {
        volume_toast(vol)
    } else if player.playback.last_error().is_some() {
        "Ошибка mpv".to_string()
    } else {
        let raw_title = player
            .playback
            .track()
            .and_then(|t| t["title"].as_str())
            .or_else(|| player.playback.track_id());
        format_title(raw_title)
    };
    let title_style = TextStyle::new(11.5, 400.0)
        .family(Theme::family(theme.font_body))
        .tracking(0.3)
        .lh_normal();
    let mut title_pill = el()
        .key(format!("card:mp3-title:{}", v.id))
        .max_w(170.0)
        .px(12.0)
        .py(4.0)
        .radius(20.0);
    if light {
        let off = theme.shadow_offset;
        title_pill = title_pill
            .linear_gradient(
                170f32.to_radians(),
                [(0.0, Color::WHITE.alpha(0.96)), (1.0, Color::WHITE.alpha(0.76))],
            )
            .box_shadow(shadow(0.0, 1.0, 0.0, 0.0, Color::WHITE, true))
            .box_shadow(shadow(
                off * 0.3,
                off * 0.5,
                off * 1.2,
                0.0,
                theme.fg.alpha(theme.glass_shadow * 0.3),
                false,
            ))
            .child(text(title_text).font(title_style).color(v.ink).single_line().truncate());
    } else if theme.uses_glass_shader() {
        let content = el()
            .px(12.0)
            .py(4.0)
            .child(
                text(title_text)
                    .font(title_style)
                    .color(v.ink)
                    .single_line()
                    .truncate(),
            );
        title_pill = v.surface_tile(
            el().key(format!("card:mp3-title:{}", v.id)).max_w(170.0),
            content,
            theme.panel_surface_color(),
            20.0,
        );
    } else {
        title_pill = title_pill
            .fill(theme.scrim.alpha(0.7))
            .border(1.0, theme.bg_elevated.alpha(0.15))
            .child(
                text(title_text)
                    .font(title_style)
                    .color(v.ink)
                    .single_line()
                    .truncate(),
            );
    }
    // Center the pill horizontally below the tile (`bottom: -32px` for ~24px height => `y = h + 8`).
    decor = decor.child(
        row()
            .absolute(-20.0, h + 8.0)
            .w(w + 40.0)
            .justify_center()
            .child(title_pill),
    );

    // AI DJ badge (`top: -28px`) when AI DJ mode is active.
    if player.ai_dj_badge_active() {
        let icon_style = TextStyle::new(9.6, 700.0).family(Theme::family(theme.font_display)).lh_normal();
        let count_style = TextStyle::new(8.8, 400.0).family(Theme::family(theme.font_display)).lh_normal();
        let count_text = player.settings.analyzed_count.to_string();
        let mut badge = row()
            .key(format!("card:mp3-ai-badge:{}", v.id))
            .items_center()
            .gap(4.0)
            .px(8.0)
            .py(3.0)
            .radius(12.0);
        if light {
            badge = badge
                .linear_gradient(
                    170f32.to_radians(),
                    [(0.0, Color::WHITE.alpha(0.94)), (1.0, Color::WHITE.alpha(0.76))],
                )
                .border(1.0, Color::WHITE.alpha(0.85))
                .child(text("AI").font(icon_style).color(v.ink))
                .child(text(count_text).font(count_style).color(v.ink.alpha(0.85)));
        } else {
            badge = badge
                .fill(theme.scrim.alpha(0.6))
                .border(1.0, theme.bg_elevated.alpha(0.4))
                .box_shadow(shadow(0.0, 0.0, 8.0, 0.0, theme.bg_elevated.alpha(0.18), false))
                .child(text("AI").font(icon_style).color(v.ink))
                .child(text(count_text).font(count_style).color(v.ink.alpha(0.85)));
        }
        decor = decor.child(
            row()
                .absolute(-20.0, -28.0)
                .w(w + 40.0)
                .justify_center()
                .child(badge),
        );
    }

    decor
}
