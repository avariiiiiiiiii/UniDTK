//! The theme for the native host: the stored `config.theme` normalized onto schema v5 (the
//! built-in preset of the same id is the base, Nothing Classic otherwise; malformed fields keep
//! the base's value; v4 records migrate cleanly from `material` into elementary properties).
//! `r[theme.tokens-only]`: widgets paint with these tokens and carry no colors of their own.

use std::collections::BTreeMap;

use rune::color::hex;
use rune::{Color, Family};
use serde_json::Value;

pub const SCHEMA_VERSION: u64 = 5;

pub const PALETTE_SLOTS: [&str; 8] = ["neutral", "blue", "aqua", "mint", "lilac", "peach", "magenta", "coral"];

const SEA_PALETTE: [(&str, &str); 8] = [
    ("neutral", "#f2f4f7"),
    ("blue", "#a9c2f5"),
    ("aqua", "#9ee3e0"),
    ("mint", "#b5e8b0"),
    ("lilac", "#c9b8f2"),
    ("peach", "#ffd49a"),
    ("magenta", "#f2a6d8"),
    ("coral", "#f7a38c"),
];

/// `PRESET_GEOMETRY`: the default card sizes both built-in presets carry.
const PRESET_GEOMETRY: [(&str, f32, f32); 5] = [
    ("clock", 207.0, 187.0),
    ("mp3-player", 250.0, 250.0),
    ("telegram", 55.0, 593.0),
    ("glyph-bar", 14.0, 167.0),
    ("folder", 67.0, 67.0),
];

/// The font stacks a theme may name (`FONT_DISPLAY_OPTIONS`, `FONT_BODY_OPTIONS`,
/// `FONT_MONO_OPTIONS`), and the family list Rune resolves for each.
const FONT_STACKS: [(&str, &str); 7] = [
    ("'Ndot', monospace", "Ndot, Ndot 55"),
    ("'Geist', sans-serif", "Geist"),
    ("'Segoe UI', 'Geist', sans-serif", "Segoe UI, Geist"),
    ("system-ui, sans-serif", "Segoe UI"),
    ("'Consolas', 'Courier New', monospace", "Consolas, Courier New"),
    ("'Cascadia Code', 'Consolas', monospace", "Cascadia Code, Consolas"),
    ("ui-monospace, monospace", "ui-monospace"),
];
const DISPLAY_FONTS: [&str; 4] = ["'Ndot', monospace", "'Geist', sans-serif", "'Segoe UI', 'Geist', sans-serif", "system-ui, sans-serif"];
const BODY_FONTS: [&str; 4] = ["'Geist', sans-serif", "'Segoe UI', 'Geist', sans-serif", "system-ui, sans-serif", "'Ndot', monospace"];
const MONO_FONTS: [&str; 3] = ["'Consolas', 'Courier New', monospace", "'Cascadia Code', 'Consolas', monospace", "ui-monospace, monospace"];

/// Elementary card coloring mode: one shared base color + manual foreground, or per-widget
/// palette tints with automatic OKLCH ink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardColorMode {
    Single,
    Palette,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub id: String,
    pub card_color_mode: CardColorMode,
    pub border_opacity: f32,
    pub accent: Color,
    pub on_accent: Color,
    pub bg_base: Color,
    pub fg: Color,
    pub bg_elevated: Color,
    pub scrim: Color,
    pub surface: Color,
    pub surface_deep: Color,
    pub status_ok: Color,
    pub status_warn: Color,
    pub status_error: Color,
    pub status_info: Color,
    pub glass_opacity: f32,
    pub glass_rim: f32,
    pub glass_sheen: f32,
    pub glass_shadow: f32,
    pub blur: f32,
    pub radius_card: f32,
    pub radius_surface: f32,
    pub motion_scale: f32,
    /// `motionProfile`: responsive, balanced or fluid (`motion.rs`).
    pub motion_profile: &'static str,
    pub glass_grain: f32,
    pub glass_depth: f32,
    pub ink_depth: f32,
    pub surface_tint: f32,
    pub shadow_offset: f32,
    pub radius_strip: f32,
    pub font_display: &'static str,
    pub font_body: &'static str,
    pub font_mono: &'static str,
    /// Whether opened desktop folders tint real app/game icons to theme monochrome (`"mono"`).
    pub folder_icons_mono: bool,
    palette: BTreeMap<String, Color>,
    tint_map: BTreeMap<String, String>,
    sizes: BTreeMap<String, (f32, f32)>,
    /// Module-declared look options (`r[theme.module-contracts]`, e.g. `mgLayout`, `avatarColor`).
    look_options: BTreeMap<String, Value>,
}

fn color(value: &str) -> Color {
    hex(value).unwrap_or(Color::BLACK)
}

/// `"r, g, b"` (the page's `*Rgb` tokens) as a color; `isRgbString` decides what is valid.
fn rgb_triplet(value: &str) -> Option<Color> {
    let parts: Vec<u8> = value.split(',').map(|part| part.trim().parse().ok()).collect::<Option<_>>()?;
    let [r, g, b] = parts[..] else { return None };
    hex(&format!("#{r:02x}{g:02x}{b:02x}"))
}

/// `normalizeHex`: `#rgb` or `#rrggbb` only.
fn hex_field(value: &Value) -> Option<Color> {
    let text = value.as_str()?.trim();
    let digits = text.strip_prefix('#')?;
    (matches!(digits.len(), 3 | 6) && digits.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex(text)).flatten()
}

impl Theme {
    /// Nothing Classic (`BUILTIN_PRESETS[0]`), the base of every unknown theme.
    pub fn nothing_classic() -> Theme {
        Theme {
            id: "nothing-dark".into(),
            card_color_mode: CardColorMode::Single,
            border_opacity: 0.12,
            accent: color("#d71921"),
            on_accent: Color::WHITE,
            bg_base: color("#0f121e"),
            fg: Color::WHITE,
            bg_elevated: Color::WHITE,
            scrim: Color::BLACK,
            surface: color("#121218"),
            surface_deep: color("#0c0c10"),
            status_ok: color("#34c759"),
            status_warn: color("#ffd60a"),
            status_error: color("#ff3b30"),
            status_info: color("#0a84ff"),
            glass_opacity: 0.78,
            glass_rim: 0.0,
            glass_sheen: 0.0,
            glass_shadow: 0.0,
            blur: 16.0,
            radius_card: 16.0,
            radius_surface: 24.0,
            motion_scale: 1.0,
            motion_profile: "balanced",
            glass_grain: 0.0,
            glass_depth: 0.0,
            ink_depth: 0.3,
            surface_tint: 0.0,
            shadow_offset: 0.0,
            radius_strip: 24.0,
            font_display: "'Ndot', monospace",
            font_body: "'Geist', sans-serif",
            font_mono: "'Consolas', 'Courier New', monospace",
            folder_icons_mono: true,
            palette: SEA_PALETTE.iter().map(|(slot, value)| (slot.to_string(), color(value))).collect(),
            tint_map: [("panel", "lilac"), ("folder", "mint")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            sizes: PRESET_GEOMETRY.iter().map(|(id, w, h)| (id.to_string(), (*w, *h))).collect(),
            look_options: [
                ("mgLayout".to_string(), Value::String("bare".into())),
                ("avatarColor".to_string(), Value::Bool(false)),
            ].into_iter().collect(),
        }
    }

    /// Sea Glass (`BUILTIN_PRESETS[1]`).
    pub fn sea_glass() -> Theme {
        Theme {
            id: "sea-glass".into(),
            card_color_mode: CardColorMode::Palette,
            border_opacity: 0.0,
            accent: color("#4a5fc1"),
            on_accent: Color::WHITE,
            bg_base: color("#f2f4f7"),
            fg: color("#1e2230"),
            bg_elevated: color("#1e2230"),
            scrim: color("#283046"),
            surface: color("#f2f4f7"),
            surface_deep: color("#e2e6ee"),
            status_ok: color("#1a7f37"),
            status_warn: color("#9a6700"),
            status_error: color("#c4402a"),
            status_info: color("#0969da"),
            glass_opacity: 0.9,
            glass_rim: 0.85,
            glass_sheen: 0.6,
            glass_shadow: 0.6,
            blur: 0.0,
            radius_card: 20.0,
            radius_surface: 30.0,
            motion_scale: 1.0,
            glass_grain: 0.22,
            glass_depth: 0.6,
            ink_depth: 0.3,
            surface_tint: 0.35,
            shadow_offset: 10.0,
            radius_strip: 999.0,
            font_display: "'Ndot', monospace",
            font_body: "'Segoe UI', 'Geist', sans-serif",
            font_mono: "'Consolas', 'Courier New', monospace",
            folder_icons_mono: false,
            look_options: [
                ("mgLayout".to_string(), Value::String("pills".into())),
                ("avatarColor".to_string(), Value::Bool(true)),
            ].into_iter().collect(),
            ..Theme::nothing_classic()
        }
    }

    fn builtin(id: &str) -> Option<Theme> {
        match id {
            "nothing-dark" => Some(Theme::nothing_classic()),
            "sea-glass" => Some(Theme::sea_glass()),
            _ => None,
        }
    }

    /// `normalizeTheme`: the stored record onto schema v5. Built-ins under v3 or earlier take the
    /// current built-in style (keeping only sizes); v4 records keep user values and migrate
    /// `material` into `cardColorMode` and `borderOpacity`.
    pub fn normalize(raw: &Value) -> Theme {
        let Some(record) = raw.as_object() else { return Theme::nothing_classic() };
        let builtin = record.get("id").and_then(Value::as_str).and_then(Theme::builtin);
        let is_builtin = builtin.is_some();
        let mut theme = builtin.unwrap_or_else(Theme::nothing_classic);
        let version = record.get("schemaVersion").and_then(Value::as_u64).unwrap_or(0);
        let legacy_v3_builtin = is_builtin && version < 4;
        if !legacy_v3_builtin {
            theme.apply(record, version < SCHEMA_VERSION);
        }
        // Stored Sea Glass / light custom records from earlier builds carried `#ffffff` as
        // `bgElevRgb`, which vanishes over light surfaces (#481). Flip pure white to the
        // theme's foreground ink whenever the panel surface is light.
        if theme.is_light_surface() && theme.bg_elevated == Color::WHITE {
            theme.bg_elevated = theme.fg;
        }
        // r[theme.contrast]: `on_accent` must keep at least 4.5:1 against `accent`
        // (or fall back to the better of white and near-black) so any user-chosen
        // accent keeps solid buttons, badges and avatars readable in every widget.
        theme.on_accent = readable_on(theme.accent, theme.on_accent);
        if let Some(sizes) = record.get("sizes").and_then(Value::as_object) {
            for (id, size) in sizes {
                let side = |key: &str| size.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()).map(|n| n.clamp(8.0, 2000.0).round() as f32);
                if let (Some(w), Some(h), true) = (side("w"), side("h"), (1..=64).contains(&id.len())) {
                    theme.sizes.insert(id.clone(), (w, h));
                }
            }
        }
        theme
    }

    fn apply(&mut self, record: &serde_json::Map<String, Value>, migrate_v4: bool) {
        let field = |key: &str| record.get(key).unwrap_or(&Value::Null);
        for (key, slot) in [
            ("accent", &mut self.accent),
            ("statusOk", &mut self.status_ok),
            ("statusWarn", &mut self.status_warn),
            ("statusError", &mut self.status_error),
            ("statusInfo", &mut self.status_info),
        ] {
            if let Some(value) = hex_field(field(key)) {
                *slot = value;
            }
        }
        for (key, slot) in [
            ("bgBase", &mut self.bg_base),
            ("fgRgb", &mut self.fg),
            ("onAccentRgb", &mut self.on_accent),
            ("bgElevRgb", &mut self.bg_elevated),
            ("scrimRgb", &mut self.scrim),
            ("surfaceRgb", &mut self.surface),
            ("surfaceDeepRgb", &mut self.surface_deep),
        ] {
            if let Some(value) = field(key).as_str().and_then(rgb_triplet) {
                *slot = value;
            }
        }
        for (key, slot, min, max, round) in [
            ("glassOpacity", &mut self.glass_opacity, 0.0, 1.0, false),
            ("glassRim", &mut self.glass_rim, 0.0, 1.0, false),
            ("glassSheen", &mut self.glass_sheen, 0.0, 1.0, false),
            ("glassShadow", &mut self.glass_shadow, 0.0, 1.0, false),
            ("blur", &mut self.blur, 0.0, 48.0, true),
            ("radiusCard", &mut self.radius_card, 0.0, 32.0, true),
            ("radiusSurface", &mut self.radius_surface, 0.0, 48.0, true),
            ("motionScale", &mut self.motion_scale, 0.0, 3.0, false),
            ("glassGrain", &mut self.glass_grain, 0.0, 1.0, false),
            ("glassDepth", &mut self.glass_depth, 0.0, 1.0, false),
            ("inkDepth", &mut self.ink_depth, 0.15, 0.38, false),
            ("surfaceTint", &mut self.surface_tint, 0.0, 1.0, false),
            ("shadowOffset", &mut self.shadow_offset, 0.0, 24.0, true),
            ("radiusStrip", &mut self.radius_strip, 0.0, 999.0, true),
            ("borderOpacity", &mut self.border_opacity, 0.0, 0.4, false),
        ] {
            if let Some(n) = field(key).as_f64().filter(|n| n.is_finite()) {
                let n = n.clamp(min, max);
                *slot = if round { n.round() } else { n } as f32;
            }
        }
        for (key, slot, allowed) in [
            ("fontDisplay", &mut self.font_display, &DISPLAY_FONTS[..]),
            ("fontBody", &mut self.font_body, &BODY_FONTS[..]),
            ("fontMono", &mut self.font_mono, &MONO_FONTS[..]),
        ] {
            if let Some(stack) = field(key).as_str().and_then(|value| allowed.iter().find(|option| **option == value)) {
                *slot = stack;
            }
        }
        if let Some(profile) = field("motionProfile").as_str().and_then(|value| ["responsive", "balanced", "fluid"].into_iter().find(|p| *p == value)) {
            self.motion_profile = profile;
        }
        match field("cardColorMode").as_str() {
            Some("single") => self.card_color_mode = CardColorMode::Single,
            Some("palette") => self.card_color_mode = CardColorMode::Palette,
            _ => {}
        }
        match field("folderIcons").as_str() {
            Some("mono") => self.folder_icons_mono = true,
            Some("color") => self.folder_icons_mono = false,
            _ => {}
        }
        if migrate_v4 {
            let legacy_material = field("material").as_str();
            if record.get("cardColorMode").is_none() {
                match legacy_material {
                    Some("single") | Some("flat") => self.card_color_mode = CardColorMode::Single,
                    Some("palette") | Some("jelly") => self.card_color_mode = CardColorMode::Palette,
                    _ => {}
                }
            }
            if record.get("borderOpacity").is_none() {
                match legacy_material {
                    Some("jelly") => self.border_opacity = 0.0,
                    Some("flat") => self.border_opacity = 0.12,
                    _ => {}
                }
            }
            if legacy_material == Some("flat") && (self.surface_tint - 0.35).abs() < 1e-4 {
                self.surface_tint = 0.0;
            }
        }
        if let Some(mg_layout) = field("mgLayout").as_str().filter(|v| matches!(*v, "bare" | "panel" | "pills")) {
            let migrated = if migrate_v4 && field("material").as_str() == Some("flat") && mg_layout == "panel" {
                "bare"
            } else {
                mg_layout
            };
            self.look_options.insert("mgLayout".into(), Value::String(migrated.into()));
        }
        if let Some(avatar) = field("avatarColor").as_bool() {
            self.look_options.insert("avatarColor".into(), Value::Bool(avatar));
        }
        if let Some(palette) = field("palette").as_object() {
            for slot in PALETTE_SLOTS {
                if let Some(value) = palette.get(slot).and_then(hex_field) {
                    self.palette.insert(slot.to_string(), value);
                }
            }
        }
        if let Some(map) = field("tintMap").as_object() {
            for (target, slot) in map {
                let well_formed = (1..=64).contains(&target.len()) && target.chars().all(|c| c.is_alphanumeric() || "_.:-".contains(c));
                if let Some(slot) = slot.as_str().filter(|slot| well_formed && PALETTE_SLOTS.contains(slot)) {
                    self.tint_map.insert(target.clone(), slot.to_string());
                }
            }
        }
        if let Some(id) = field("id").as_str().filter(|id| (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_alphanumeric() || "_.-".contains(c))) {
            self.id = id.to_string();
        }
    }

    /// `tintSlot`: the slot name a target wears.
    pub fn tint_slot(&self, target: &str, role: &str, default: &str) -> String {
        self.tint_map
            .get(target)
            .or_else(|| self.tint_map.get(&format!("role:{role}")))
            .map_or_else(|| default.to_string(), String::clone)
    }

    /// `tintSlot`: the palette slot of a tint target, then of its role, then the module's default.
    pub fn tint(&self, target: &str, role: &str, default: &str) -> Color {
        let slot = self
            .tint_map
            .get(target)
            .or_else(|| self.tint_map.get(&format!("role:{role}")))
            .map_or(default, String::as_str);
        self.palette.get(slot).or_else(|| self.palette.get("neutral")).copied().unwrap_or(Color::WHITE)
    }

    /// The opaque base color of a card: its palette tint in Palette mode, `bg_base` in Single mode.
    pub fn card_fill_color(&self, tint: Color) -> Color {
        match self.card_color_mode {
            CardColorMode::Palette => tint,
            CardColorMode::Single => self.bg_base,
        }
    }

    /// The opaque wash color of an expanded card or popup owning `tint`.
    pub fn surface_wash(&self, tint: Color) -> Color {
        let base = self.card_fill_color(tint);
        if self.surface_tint <= 0.0 {
            self.surface
        } else {
            mix_oklch(base, self.surface_tint, self.surface)
        }
    }

    /// The opaque color of a shell panel (side menu, explorer).
    pub fn panel_surface_color(&self) -> Color {
        let base = match self.card_color_mode {
            CardColorMode::Palette => self.tint("panel", "calm", "lilac"),
            CardColorMode::Single => self.bg_base,
        };
        if self.surface_tint <= 0.0 {
            self.surface
        } else {
            mix_oklch(base, self.surface_tint, self.surface)
        }
    }

    /// True when the panel surface is light (OKLCH L >= 0.58): drives light-vs-dark wells,
    /// hover pills, and icon contrast automatically without a hardcoded material toggle.
    pub fn is_light_surface(&self) -> bool {
        oklch_of(self.panel_surface_color()).0 >= 0.58
    }

    /// True when the card with `tint` has a light body (OKLCH L >= 0.58).
    pub fn is_light_card(&self, tint: Color) -> bool {
        oklch_of(self.card_fill_color(tint)).0 >= 0.58
    }

    /// The text and stroke color of a widget with this tint: automatic same-hue ink in Palette
    /// mode (dark ink on light cards, light ink on dark cards), manual `fg` in Single mode.
    pub fn ink_on(&self, tint: Color) -> Color {
        match self.card_color_mode {
            CardColorMode::Palette => ink_for(tint, self.ink_depth),
            CardColorMode::Single => self.fg,
        }
    }

    /// The text color of the side menu / shell panel.
    pub fn panel_ink(&self) -> Color {
        match self.card_color_mode {
            CardColorMode::Palette => {
                let surface = self.panel_surface_color();
                if oklch_of(surface).0 >= 0.55 {
                    ink_for(self.tint("panel", "calm", "lilac"), self.ink_depth)
                } else {
                    ink_for(surface, self.ink_depth)
                }
            }
            CardColorMode::Single => self.fg,
        }
    }

    /// Accent color adapted for foreground text, icons and tinted active pills over `surface`
    /// (`r[theme.contrast]`): kept exact when already >= 4.5:1 against `surface`; otherwise
    /// shifted in OKLCH lightness away from `surface` (preserving hue) until WCAG AA 4.5:1 is
    /// reached, falling back to readable surface ink for near-achromatic accents (e.g. a white
    /// accent on a light Sea Glass pastel card).
    pub fn accent_ink_on(&self, surface: Color) -> Color {
        if contrast_ratio(surface, self.accent) >= 4.5 {
            return self.accent;
        }
        let (surf_l, _, _) = oklch_of(surface);
        let (acc_l, acc_c, acc_h) = oklch_of(self.accent);
        let light_surface = surf_l >= 0.55;
        if acc_c < 0.025 {
            return readable_on(surface, ink_for(surface, self.ink_depth));
        }
        let target = 4.6_f32;
        let (mut lo, mut hi) = if light_surface {
            (0.08_f32, acc_l.min(0.68))
        } else {
            (acc_l.max(0.50), 0.96_f32)
        };
        let extreme = oklch_in_gamut(if light_surface { lo } else { hi }, acc_c, acc_h, 1.0);
        if contrast_ratio(surface, extreme) < target {
            return readable_on(surface, ink_for(surface, self.ink_depth));
        }
        for _ in 0..18 {
            let mid = 0.5 * (lo + hi);
            let cand = oklch_in_gamut(mid, acc_c, acc_h, 1.0);
            if contrast_ratio(surface, cand) >= target {
                if light_surface { lo = mid; } else { hi = mid; }
            } else if light_surface {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        oklch_in_gamut(if light_surface { lo } else { hi }, acc_c, acc_h, 1.0)
    }

    /// Accent color adapted to stay >= 4.5:1 on the shell panel / Explorer surface.
    pub fn panel_accent_ink(&self) -> Color {
        self.accent_ink_on(self.panel_surface_color())
    }

    /// `resolvePresetSize`: the theme's default size of a widget type.
    pub fn size_of(&self, widget: &str) -> Option<(f32, f32)> {
        self.sizes.get(widget).copied()
    }

    /// Reads a string module look option (`r[theme.module-contracts]`, e.g. `"mgLayout"`).
    pub fn look_str(&self, key: &str) -> Option<&str> {
        self.look_options.get(key).and_then(Value::as_str)
    }

    /// Reads a boolean module look option (`r[theme.module-contracts]`, e.g. `"avatarColor"`).
    pub fn look_bool(&self, key: &str) -> Option<bool> {
        self.look_options.get(key).and_then(Value::as_bool)
    }

    /// CSS's `line-height: normal` of a theme font stack, as a share of the size.
    pub fn normal_line(stack: &str) -> f32 {
        match stack {
            "'Ndot', monospace" => 1.2,
            "'Geist', sans-serif" => 1.3,
            "'Consolas', 'Courier New', monospace" | "ui-monospace, monospace" => 1.1709,
            "'Cascadia Code', 'Consolas', monospace" => 1.1719,
            _ => 1.3301,
        }
    }

    /// The Rune family list for a theme font stack.
    pub fn family(stack: &str) -> Family {
        let list = FONT_STACKS.iter().find(|(css, _)| *css == stack).map_or("Segoe UI", |(_, rune)| rune);
        if list == "ui-monospace" { Family::SystemMono } else { Family::Named(list) }
    }

    /// The motion this theme asks for (`motionProfile`, `motionScale`), with the system's
    /// reduced-motion setting.
    pub fn motion(&self) -> crate::motion::Motion {
        crate::motion::Motion::new(crate::motion::Profile::parse(self.motion_profile), self.motion_scale)
    }
}

/// WCAG 2.1 contrast ratio of two linear-sRGB colors (`contrastRatio`).
pub fn contrast_ratio(a: Color, b: Color) -> f32 {
    let luminance = |c: Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    let (hi, lo) = {
        let (x, y) = (luminance(a), luminance(b));
        if x > y { (x, y) } else { (y, x) }
    };
    (hi + 0.05) / (lo + 0.05)
}

/// `readableOn` (`r[theme.contrast]`): keeps `preferred` over `surface` while contrast is at
/// least 4.5:1 (WCAG AA), otherwise picks the higher-contrast of white and near-black.
pub fn readable_on(surface: Color, preferred: Color) -> Color {
    if contrast_ratio(surface, preferred) >= 4.5 {
        return preferred;
    }
    let dark = rune::color::hex("#101014").unwrap_or(Color::BLACK);
    if contrast_ratio(surface, Color::WHITE) >= contrast_ratio(surface, dark) { Color::WHITE } else { dark }
}

/// OKLab of a linear sRGB color: lightness, chroma, hue in radians.
pub fn oklch_of(color: Color) -> (f32, f32, f32) {
    let [l, a, b, _] = color.to_oklab();
    (l, a.hypot(b), b.atan2(a))
}

/// Linear sRGB of an OKLCH color (`oklchToLinear`); components may fall outside 0..=1.
fn linear_of(l: f32, c: f32, h: f32) -> [f32; 3] {
    let (a, b) = (c * h.cos(), c * h.sin());
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let (l3, m3, s3) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
    [
        4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_93 * s3,
        -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_4 * s3,
        -0.004_196_086 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3,
    ]
}

fn in_gamut(rgb: [f32; 3]) -> bool {
    rgb.iter().all(|v| (-1e-4..=1.0 + 1e-4).contains(v))
}

/// Whether an OKLCH colour fits sRGB as it is (`inGamut(oklchToLinear(...))`).
pub fn linear_in_gamut(l: f32, c: f32, h: f32) -> bool {
    in_gamut(linear_of(l, c, h))
}

/// `linearToHex(oklchToLinear(l, c, h))`: `#rrggbb`, each channel clipped and rounded.
pub fn oklch_hex(l: f32, c: f32, h: f32) -> String {
    let encode = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (s.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    let [r, g, b] = linear_of(l, c, h).map(encode);
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// The OKLCH hue of a `#rrggbb` colour, in degrees (`hexToOklch(hex)[2]` in degrees).
pub fn hue_degrees(hex_color: &str) -> f64 {
    let (_, _, h) = oklch_of(hex(hex_color).unwrap_or(Color::BLACK));
    f64::from(h).to_degrees()
}

/// An OKLCH color with its chroma reduced until it fits sRGB, as `inkFor` does and as CSS
/// maps an `oklch()` relative color into the display gamut.
pub fn oklch_in_gamut(l: f32, c: f32, h: f32, alpha: f32) -> Color {
    let mut chroma = c.max(0.0);
    let mut rgb = linear_of(l, chroma, h);
    while !in_gamut(rgb) && chroma > 0.005 {
        chroma *= 0.92;
        rgb = linear_of(l, chroma, h);
    }
    let clip = |v: f32| v.clamp(0.0, 1.0);
    Color { r: clip(rgb[0]), g: clip(rgb[1]), b: clip(rgb[2]), a: alpha }
}

/// `inkFor`: readable same-hue ink for a tinted surface.
/// Light surfaces (L >= 0.55, e.g. Sea Glass pastels) get deep same-hue ink at lightness `depth`;
/// dark surfaces (L < 0.55, e.g. dark palette themes) get luminous same-hue light ink.
pub fn ink_for(surface: Color, depth: f32) -> Color {
    let (l, chroma, hue) = oklch_of(surface);
    if l >= 0.55 {
        oklch_in_gamut(depth, (chroma * 2.0 + 0.05).min(0.16), hue, 1.0)
    } else {
        let light = (1.0 - depth * 0.35).clamp(0.84, 0.94);
        oklch_in_gamut(light, (chroma * 0.8 + 0.02).min(0.08), hue, 1.0)
    }
}

/// `oklch(from tint calc(l + dl) calc(c * kc + dc) h / alpha)`.
pub fn derived(tint: Color, dl: f32, kc: f32, dc: f32, alpha: f32) -> Color {
    let (l, c, h) = oklch_of(tint);
    oklch_in_gamut(l + dl, c * kc + dc, h, alpha)
}

/// `oklch(from tint calc(l * kl) calc(c * kc + dc) h / alpha)`.
pub fn scaled(tint: Color, kl: f32, kc: f32, dc: f32, alpha: f32) -> Color {
    let (l, c, h) = oklch_of(tint);
    oklch_in_gamut(l * kl, c * kc + dc, h, alpha)
}

/// `color-mix(in oklch, a share, b)`: hue the shorter way round, as CSS does.
pub fn mix_oklch(a: Color, share: f32, b: Color) -> Color {
    let ((la, ca, ha), (lb, cb, hb)) = (oklch_of(a), oklch_of(b));
    let (ha, hb) = match (ca < 1e-4, cb < 1e-4) {
        (true, false) => (hb, hb),
        (false, true) => (ha, ha),
        _ => (ha, hb),
    };
    let mut delta = hb - ha;
    if delta > std::f32::consts::PI {
        delta -= std::f32::consts::TAU;
    } else if delta < -std::f32::consts::PI {
        delta += std::f32::consts::TAU;
    }
    let t = 1.0 - share;
    oklch_in_gamut(la + (lb - la) * t, ca + (cb - ca) * t, ha + delta * t, a.a + (b.a - a.a) * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn srgb(color: Color) -> [i32; 3] {
        let value = color.hex();
        [1, 3, 5].map(|i| i32::from_str_radix(&value[i..i + 2], 16).unwrap())
    }

    /// A v4 stored Sea Glass record with the user's own colours migrates to v5 intact.
    fn stored_theme() -> Theme {
        Theme::normalize(&json!({
            "id": "sea-glass", "schemaVersion": 4, "material": "jelly",
            "accent": "#e6cf94", "inkDepth": 0.3, "glassOpacity": 0.9, "radiusCard": 20, "shadowOffset": 10,
            "palette": { "lilac": "#cccbff", "coral": "#ffc0ae", "mint": "#febcd0" },
            "tintMap": { "clock": "lilac", "role:calm": "lilac", "folder": "coral" },
            "sizes": { "clock": { "w": 207, "h": 187 } },
        }))
    }

    #[test]
    fn the_clock_ink_is_the_one_the_page_paints() {
        let theme = stored_theme();
        let tint = theme.tint("clock", "calm", "lilac");
        assert_eq!(srgb(tint), [0xcc, 0xcb, 0xff]);
        let ink = srgb(theme.ink_on(tint));
        assert!(ink.iter().zip([46, 12, 120]).all(|(got, want)| (got - want).abs() <= 3), "ink {ink:?}");
        assert_eq!(srgb(theme.accent), [230, 207, 148]);
        assert_eq!(theme.card_color_mode, CardColorMode::Palette);
        assert!(theme.is_light_surface());
    }

    #[test]
    fn dark_palette_cards_get_luminous_ink_automatically() {
        let dark_blue = color("#16213e");
        let ink = ink_for(dark_blue, 0.3);
        let (l, _, _) = oklch_of(ink);
        assert!(l >= 0.84, "dark card ink must stay light and readable (L={l})");
    }

    #[test]
    fn the_base_is_the_builtin_of_the_same_id_else_nothing_classic() {
        assert_eq!(Theme::normalize(&json!({ "id": "sea-glass", "schemaVersion": 5 })), Theme::sea_glass());
        let custom = Theme::normalize(&json!({ "id": "mine", "schemaVersion": 5, "glassOpacity": 0.5 }));
        assert_eq!((custom.card_color_mode, custom.glass_opacity, custom.id.as_str()), (CardColorMode::Single, 0.5, "mine"));
        assert_eq!(Theme::normalize(&json!(null)), Theme::nothing_classic());
    }

    #[test]
    fn a_builtin_from_v3_keeps_only_its_sizes() {
        let legacy = Theme::normalize(&json!({ "id": "sea-glass", "schemaVersion": 3, "accent": "#000000", "sizes": { "clock": { "w": 300, "h": 280 } } }));
        assert_eq!(legacy.accent, Theme::sea_glass().accent);
        assert_eq!(legacy.size_of("clock"), Some((300.0, 280.0)));
    }

    #[test]
    fn numbers_are_clamped_and_malformed_fields_keep_the_base() {
        let theme = Theme::normalize(&json!({
            "id": "sea-glass", "schemaVersion": 5, "radiusCard": 50.4, "inkDepth": 0.9, "shadowOffset": 3.6,
            "glassOpacity": "x", "accent": "nope", "fgRgb": "1, 2", "cardColorMode": "glass", "fontDisplay": "Comic Sans",
            "borderOpacity": 2.0,
            "palette": { "lilac": 5 }, "tintMap": { "clock": "purple" },
        }));
        assert_eq!((theme.radius_card, theme.ink_depth, theme.shadow_offset, theme.border_opacity), (32.0, 0.38, 4.0, 0.4));
        let base = Theme::sea_glass();
        assert_eq!((theme.glass_opacity, theme.accent, theme.fg, theme.card_color_mode, theme.font_display), (base.glass_opacity, base.accent, base.fg, base.card_color_mode, base.font_display));
        assert_eq!(srgb(theme.tint("clock", "calm", "lilac")), [0xc9, 0xb8, 0xf2]);
    }

    #[test]
    fn a_tint_falls_back_to_its_role_then_to_the_module_default() {
        let theme = stored_theme();
        assert_eq!(srgb(theme.tint("unknown", "calm", "mint")), [0xcc, 0xcb, 0xff]);
        assert_eq!(srgb(theme.tint("unknown", "nobody", "coral")), [0xff, 0xc0, 0xae]);
    }

    #[test]
    fn single_color_widgets_paint_with_the_theme_foreground() {
        let classic = Theme::nothing_classic();
        assert_eq!(classic.ink_on(color("#cccbff")), Color::WHITE);
        assert!(!classic.is_light_surface());
    }

    #[test]
    fn font_stacks_map_to_rune_families() {
        assert_eq!(Theme::family("'Ndot', monospace"), Family::Named("Ndot, Ndot 55"));
        assert_eq!(Theme::family("'Segoe UI', 'Geist', sans-serif"), Family::Named("Segoe UI, Geist"));
        assert_eq!(Theme::family("ui-monospace, monospace"), Family::SystemMono);
    }

    #[test]
    fn color_mix_in_oklch_lands_between_its_ends() {
        let wash = mix_oklch(color("#cccbff"), 0.35, Color::WHITE);
        let [r, g, b] = srgb(wash);
        assert!(r > 0xcc && g > 0xcb && b >= 0xfe, "{:?}", [r, g, b]);
        assert_eq!(srgb(mix_oklch(color("#cccbff"), 1.0, Color::WHITE)), [0xcc, 0xcb, 0xff]);
    }

    #[test]
    fn a_chroma_that_does_not_fit_srgb_is_reduced_not_clipped() {
        let (l, _, _) = oklch_of(oklch_in_gamut(0.3, 0.4, 4.7, 1.0));
        assert!((l - 0.3).abs() < 0.02);
    }

    #[test]
    fn look_options_follow_presets_overrides_and_v4_flat_migration() {
        assert_eq!(Theme::nothing_classic().look_str("mgLayout"), Some("bare"));
        assert_eq!(Theme::sea_glass().look_str("mgLayout"), Some("pills"));
        assert_eq!(Theme::normalize(&json!({ "id": "nothing-dark", "schemaVersion": 5, "mgLayout": "panel" })).look_str("mgLayout"), Some("panel"));
        assert_eq!(Theme::normalize(&json!({ "id": "nothing-dark", "schemaVersion": 5, "mgLayout": "bogus" })).look_str("mgLayout"), Some("bare"));
        let v4_flat = Theme::normalize(&json!({ "id": "custom-1", "schemaVersion": 4, "material": "flat", "mgLayout": "panel" }));
        assert_eq!(v4_flat.look_str("mgLayout"), Some("bare"));
        let v4_jelly = Theme::normalize(&json!({ "id": "custom-2", "schemaVersion": 4, "material": "jelly", "mgLayout": "panel" }));
        assert_eq!(v4_jelly.look_str("mgLayout"), Some("panel"));
    }

    #[test]
    fn sea_glass_bg_elevated_contrasts_on_light_surfaces() {
        let sg = Theme::sea_glass();
        assert!(sg.is_light_surface());
        assert_ne!(sg.bg_elevated, Color::WHITE);
        assert!(oklch_of(sg.bg_elevated).0 < 0.35, "Sea Glass bg_elevated must be dark");
        // Stored legacy records with white bgElevRgb auto-correct on light surfaces.
        let legacy = Theme::normalize(&json!({
            "id": "sea-glass", "schemaVersion": 5, "bgElevRgb": "255, 255, 255",
        }));
        assert_eq!(legacy.bg_elevated, legacy.fg);
        // Dark Nothing Classic keeps white bg_elevated.
        let dark = Theme::nothing_classic();
        assert!(!dark.is_light_surface());
        assert_eq!(dark.bg_elevated, Color::WHITE);
    }

    #[test]
    fn on_accent_and_accent_ink_preserve_wcag_aa_contrast_across_themes() {
        // r[theme.contrast]: a light user accent in Sea Glass (`#f2f4f7`) with stored
        // white `onAccentRgb` must resolve to dark `on_accent` (>= 4.5:1) directly in `Theme::normalize`.
        let light_sg = Theme::normalize(&json!({
            "id": "sea-glass",
            "schemaVersion": 5,
            "accent": "#f2f4f7",
            "onAccentRgb": "255, 255, 255",
        }));
        assert!(
            contrast_ratio(light_sg.accent, light_sg.on_accent) >= 4.5,
            "light accent must get readable dark on_accent, got contrast {}",
            contrast_ratio(light_sg.accent, light_sg.on_accent)
        );
        // Default Sea Glass (`#4a5fc1`) and Nothing Classic (`#d71921`, `#f00006`) keep white on_accent.
        assert_eq!(Theme::sea_glass().on_accent, Color::WHITE);
        assert_eq!(Theme::nothing_classic().on_accent, Color::WHITE);
        let vivid_nc = Theme::normalize(&json!({
            "id": "nothing-dark",
            "schemaVersion": 5,
            "accent": "#f00006",
            "onAccentRgb": "255, 255, 255",
        }));
        assert_eq!(vivid_nc.on_accent, Color::WHITE);

        // Foreground accent ink over light Sea Glass pastel card stays >= 4.5:1 even when accent is white.
        let beige_card = light_sg.surface_wash(color("#eecb95"));
        let sg_ink = light_sg.accent_ink_on(beige_card);
        assert!(
            contrast_ratio(beige_card, sg_ink) >= 4.5,
            "white accent on pastel card must adapt to >= 4.5:1, got {}",
            contrast_ratio(beige_card, sg_ink)
        );

        // Chromatic pastel accent on light surface keeps its hue while darkening to >= 4.5:1.
        let pastel_sg = Theme::normalize(&json!({
            "id": "sea-glass",
            "schemaVersion": 5,
            "accent": "#a9c2f5",
        }));
        let pastel_ink = pastel_sg.accent_ink_on(beige_card);
        assert!(contrast_ratio(beige_card, pastel_ink) >= 4.5);
        let (_, _, h_orig) = oklch_of(pastel_sg.accent);
        let (_, c_ink, h_ink) = oklch_of(pastel_ink);
        assert!(c_ink >= 0.04, "chromatic pastel accent should keep chromaticity, got C={c_ink}");
        assert!((h_orig - h_ink).abs() < 0.25, "hue drifted: {h_orig} vs {h_ink}");

        // Default Sea Glass accent (`#4a5fc1`) stays exact on `#f2f4f7` surface and reaches >= 4.5:1 on tinted panel.
        let default_sg = Theme::sea_glass();
        assert_eq!(default_sg.accent_ink_on(default_sg.surface), default_sg.accent);
        let light_panel = default_sg.panel_surface_color();
        assert!(contrast_ratio(light_panel, default_sg.accent_ink_on(light_panel)) >= 4.5);

        // Dark accent on dark Nothing Classic card flips to readable light ink.
        let dark_accent_nc = Theme::normalize(&json!({
            "id": "nothing-dark",
            "schemaVersion": 5,
            "accent": "#101014",
        }));
        let dark_card = dark_accent_nc.surface_wash(dark_accent_nc.tint("telegram", "social", "magenta"));
        assert!(contrast_ratio(dark_card, dark_accent_nc.accent_ink_on(dark_card)) >= 4.5);

        // Nothing Classic red on dark surface stays red and reaches >= 4.5:1.
        let nc = Theme::nothing_classic();
        let dark_card = nc.surface_wash(nc.tint("telegram", "social", "magenta"));
        let nc_ink = nc.accent_ink_on(dark_card);
        assert!(contrast_ratio(dark_card, nc_ink) >= 4.5);
        let (_, c_nc, _) = oklch_of(nc_ink);
        assert!(c_nc >= 0.12, "Nothing Classic accent ink must stay vividly red, got C={c_nc}");
    }
}
