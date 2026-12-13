//! SVG glyphs, geometric shapes (DST starburst, precipitation chance donut ring),
//! and per-group tint metadata for native Micrographics.

use rune::{Color, LineCap, Shape};

/// Returns the 24x24 SVG markup for a micrographics glyph id (`modules/micrographics/ui/widget.js`).
pub fn svg(name: &str) -> &'static str {
    match name {
        "feels" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><circle cx="12" cy="5" r="2.5"/><path d="M8 21v-7H5l3-5h8l3 5h-3v7M12 14v7"/></svg>"#,
        "sunrise" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M2 18h20M5 15a7 7 0 0114 0M12 2v8M9 5l3-3 3 3M3 9l2 2M21 9l-2 2"/></svg>"#,
        "sunset" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M2 18h20M5 15a7 7 0 0114 0M12 2v8M9 7l3 3 3-3M3 9l2 2M21 9l-2 2"/></svg>"#,
        "daylength" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><circle cx="12" cy="12" r="8"/><path d="M12 6v6l4 2M12 2.2v1.5M12 20.3v1.5M2.2 12h1.5M20.3 12h1.5"/></svg>"#,
        "clear" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path transform="translate(1.2 1.2) scale(.9)" d="M12 1l2.4 5.3 5.5-2.5-1 6L24 12l-5.1 2.2 1 6-5.5-2.5L12 23l-2.4-5.3-5.5 2.5 1-6L0 12l5.1-2.2-1-6 5.5 2.5Z"/></svg>"#,
        "moon" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path d="M21 15.4A10 10 0 018.6 3a10 10 0 1012.4 12.4Z"/></svg>"#,
        "cloud" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path d="M6.5 19C3.9 19 2 17.1 2 14.6c0-2.4 1.8-4.3 4.1-4.5C6.9 7 9.2 5 12.3 5c2.8 0 5 1.7 5.9 4.1C20.8 9.7 22 11.6 22 14c0 2.8-2 5-5 5Z"/></svg>"#,
        "fog" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 5.5l4-2 5 3 5-3 4 2M3 12l4-2 5 3 5-3 4 2M3 18.5l4-2 5 3 5-3 4 2"/></svg>"#,
        "drizzle" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path d="M7 2s-5 6-5 9a5 5 0 0010 0C12 8 7 2 7 2ZM18 9s-4 5-4 8a4 4 0 008 0c0-3-4-8-4-8Z"/></svg>"#,
        "rain" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><g transform="translate(1.2 1.2) scale(.9)"><path d="M7 1S1 9 1 13a6 6 0 0012 0C13 9 7 1 7 1ZM19 7s-5 7-5 10a5 5 0 0010 0c0-3-5-10-5-10Z"/></g></svg>"#,
        "sleet" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><circle cx="3" cy="6" r="2"/><circle cx="10" cy="6" r="2"/><circle cx="17" cy="6" r="2"/><circle cx="6" cy="13" r="2"/><circle cx="13" cy="13" r="2"/><circle cx="20" cy="13" r="2"/><circle cx="3" cy="20" r="2"/><circle cx="10" cy="20" r="2"/><circle cx="17" cy="20" r="2"/></svg>"#,
        "snow" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 2.5v19M3.8 7.3l16.4 9.4M3.8 16.7l16.4-9.4M8 3l4 4 4-4M8 21l4-4 4 4M2 11l5-1-1-5M22 13l-5 1 1 5M6 19l1-5-5-1M18 5l-1 5 5 1"/></svg>"#,
        "thunder" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path transform="translate(1.2 1.2) scale(.9)" d="M11 1h10l-7 9h7L7 24l3-12H3Z"/></svg>"#,
        "thermometer" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><g transform="translate(1.2 1.2) scale(.9)"><path d="M9 14.5V5a3 3 0 016 0v9.5a5 5 0 11-6 0Z"/><path d="M12 8v10"/><circle cx="12" cy="18" r="1.6" fill="currentColor" stroke="none"/></g></svg>"#,
        "signal" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M4 19h1.6M9 19h1.6M14 19h1.6M19 19h1.6"/><path d="M4 14h4M11 14h4M18 14h2M4 9h6M13 9h6" opacity=".45"/></svg>"#,
        "offline" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><path d="M4 19h16M7 14h10M4 9h16" opacity=".9"/><path d="M4 4l16 16"/></svg>"#,
        "volume" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M5 9.5h3.5L13 5.5v13L8.5 14.5H5z"/><path d="M16.5 9.5a4 4 0 010 5"/></svg>"#,
        "mute" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M5 9.5h3.5L13 5.5v13L8.5 14.5H5z"/><path d="M16.5 9.5l4 5M20.5 9.5l-4 5"/></svg>"#,
        "wind" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M2.5 7h11a2.5 2.5 0 10-2.5-2.5M2.5 12h16.5a2.5 2.5 0 11-2.5 2.5M2.5 17h8.5a2.5 2.5 0 11-2.5 2.5"/></svg>"#,
        "partly" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path transform="translate(1.2 1.2) scale(.9)" d="M8 0l2 3 4-1-1 4 3 2-3 2 1 4-4-1-2 3-2-3-4 1 1-4-3-2 3-2-1-4 4 1Z"/><path transform="translate(1.2 1.2) scale(.9)" d="M7 21a5 5 0 010-10 6 6 0 0111 0 5 5 0 010 10Z"/></svg>"#,
        "partly-night" => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path transform="translate(1.2 1.2) scale(.9)" d="M13 10A7 7 0 017 0a7 7 0 106 10Z"/><path transform="translate(1.2 1.2) scale(.9)" d="M7 22a5 5 0 010-10 6 6 0 0111 0 5 5 0 010 10Z"/></svg>"#,
        "pin" => r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M12 21s6.5-6.2 6.5-10.5a6.5 6.5 0 10-13 0C5.5 14.8 12 21 12 21z"/><circle cx="12" cy="10.5" r="2.2"/></svg>"#,
        _ => r#"<svg viewBox="0 0 24 24" fill="currentColor"><path d="M6.5 19C3.9 19 2 17.1 2 14.6c0-2.4 1.8-4.3 4.1-4.5C6.9 7 9.2 5 12.3 5c2.8 0 5 1.7 5.9 4.1C20.8 9.7 22 11.6 22 14c0 2.8-2 5-5 5Z"/></svg>"#,
    }
}

/// Maps a micrographics token group to `(tint_target_id, role, default_palette_slot)`
/// matching `modules/micrographics/ui/metadata.json`.
pub fn tint_spec(group: &str) -> (&'static str, &'static str, &'static str) {
    match group {
        "date" => ("mg.date", "calendar", "blue"),
        "time" => ("mg.time", "calendar", "blue"),
        "freshness" => ("mg.freshness", "weather", "aqua"),
        "temperature" => ("mg.temperature", "weather", "aqua"),
        "condition" => ("mg.condition", "weather", "aqua"),
        "feels" => ("mg.feels", "weather", "aqua"),
        "wind" => ("mg.wind", "sky", "mint"),
        "precipitation" => ("mg.precipitation", "sky", "mint"),
        "precipitation-amount" => ("mg.precipitation-amount", "sky", "mint"),
        "sunrise" => ("mg.sunrise", "sky", "mint"),
        "sunset" => ("mg.sunset", "sky", "mint"),
        "daylight" => ("mg.daylight", "sky", "mint"),
        "geolocation" => ("mg.geolocation", "calendar", "blue"),
        "location" => ("mg.location", "calendar", "blue"),
        "ip-location" => ("mg.ip-location", "calendar", "blue"),
        "network" => ("mg.network", "calendar", "blue"),
        "volume" => ("mg.volume", "calendar", "blue"),
        _ => ("mg.date", "calendar", "blue"),
    }
}

/// Spoken label for icon-only tokens (accessibility description parity with `widget.js:252`).
pub fn spoken_glyph(name: &str) -> &'static str {
    match name {
        "thermometer" => "Температура",
        "feels" => "Ощущаемая температура",
        "wind" => "Ветер",
        "sunrise" => "Восход",
        "sunset" => "Закат",
        "daylength" => "Длительность светового дня",
        "rain" => "Осадки",
        "signal" => "Сеть",
        "volume" | "mute" => "Системная громкость",
        "offline" => "Сеть",
        _ => "",
    }
}

/// 18-point starburst polygon for `.mg-burst` (`DST` indicator).
pub fn burst_shape(w: f32, h: f32, fill: Color) -> Shape {
    const VERTS: [[f32; 2]; 18] = [
        [0.50, 0.00], [0.60, 0.18], [0.78, 0.08], [0.78, 0.30], [1.00, 0.36], [0.84, 0.52],
        [1.00, 0.70], [0.76, 0.72], [0.74, 0.96], [0.54, 0.84], [0.36, 1.00], [0.32, 0.78],
        [0.08, 0.86], [0.18, 0.62], [0.00, 0.48], [0.22, 0.36], [0.18, 0.12], [0.40, 0.22],
    ];
    let pts: Vec<[f32; 2]> = VERTS.iter().map(|[x, y]| [x * w, y * h]).collect();
    Shape::new().fill(pts, fill)
}

/// Donut progress ring for `.mg-chance` (background ring at 20% alpha + clockwise arc from 12 o'clock).
pub fn chance_ring_shape(size: f32, pct: f32, color: Color) -> Shape {
    let cx = size / 2.0;
    let cy = size / 2.0;
    let track_r = (size / 2.0 - 1.0).max(1.0);
    let track_pts: Vec<[f32; 2]> = (0..=36)
        .map(|i| {
            let a = std::f32::consts::TAU * (i as f32 / 36.0) - std::f32::consts::FRAC_PI_2;
            [cx + track_r * a.cos(), cy + track_r * a.sin()]
        })
        .collect();
    let mut shape = Shape::new().stroke_with(track_pts, true, 2.0, LineCap::Butt, color.alpha(0.2));

    let clamped = pct.clamp(0.0, 100.0);
    if clamped > 0.0 {
        let stroke_w = (size * 0.20).max(2.0);
        let arc_r = (size * 0.5 - stroke_w * 0.5).max(1.0);
        let sweep = std::f32::consts::TAU * (clamped / 100.0);
        let steps = ((clamped / 100.0) * 36.0).ceil().clamp(4.0, 36.0) as usize;
        let arc_pts: Vec<[f32; 2]> = (0..=steps)
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2 + sweep * (i as f32 / steps as f32);
                [cx + arc_r * a.cos(), cy + arc_r * a.sin()]
            })
            .collect();
        shape = shape.stroke_with(arc_pts, clamped >= 99.9, stroke_w, LineCap::Butt, color);
    }
    shape
}

/// Refresh / cycle icon (`↻`) for the arrange-mode style switcher.
pub const STYLE_SWITCHER_SVG: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 11-3.2-6.9"/><polyline points="21 3 21 9 15 9"/></svg>"#;
