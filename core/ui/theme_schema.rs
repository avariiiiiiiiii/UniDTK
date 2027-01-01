//! The theme schema in one place: version 6 of the record the Look menu edits and the native host
//! paints with. `theme.rs` (the colours the host paints with), `theme_record.rs` (the stored JSON
//! record) and the Look pane read this table, so a token is added once here and every layer sees
//! it at the same time — there is no second list of fields to keep in step.
//!
//! Schema v6 adds seven orthogonal optical glass and surface translucency tokens next to the v5
//! elementary set: `surfaceOpacity` / `surfaceBlur` separate the shell's panels from the cards
//! (`glassOpacity` / `blur`), and `glassRefraction`, `glassDispersion`, `glassBevel`,
//! `glassSpecular` and `glassVibrancy` describe the lens itself rather than its tint.
//!
//! `r[theme.tokens-only]`: widgets paint with these tokens and carry no colours of their own.
//! `r[theme.per-theme-colors]`: every token belongs to the theme, never to a widget.
//! `r[theme.contrast]`: the ink and accent tokens keep WCAG AA contrast on every preset.

/// The schema this build writes; older records migrate in place on read.
pub const SCHEMA_VERSION: u64 = 6;

/// The eight palette slots every theme carries, in the page's order.
pub const PALETTE_SLOTS: [&str; 8] = ["neutral", "blue", "aqua", "mint", "lilac", "peach", "magenta", "coral"];

/// The personal pastel palette the first-run roll starts from (a light Sea Glass set).
pub const SEA_PALETTE: [(&str, &str); 8] = [
    ("neutral", "#f2f4f7"),
    ("blue", "#a9c2f5"),
    ("aqua", "#9ee3e0"),
    ("mint", "#b5e8b0"),
    ("lilac", "#c9b8f2"),
    ("peach", "#ffd49a"),
    ("magenta", "#f2a6d8"),
    ("coral", "#f7a38c"),
];

/// The default card sizes a fresh theme carries, as `(widget id, w, h)`.
pub const PRESET_GEOMETRY: [(&str, f32, f32); 5] = [
    ("clock", 207.0, 187.0),
    ("mp3-player", 250.0, 250.0),
    ("telegram", 55.0, 593.0),
    ("glyph-bar", 14.0, 167.0),
    ("folder", 67.0, 67.0),
];

/// The font stacks a theme may name, and the family list Rune resolves for each.
pub const FONT_STACKS: [(&str, &str); 7] = [
    ("'Ndot', monospace", "Ndot, Ndot 55"),
    ("'Geist', sans-serif", "Geist"),
    ("'Segoe UI', 'Geist', sans-serif", "Segoe UI, Geist"),
    ("system-ui, sans-serif", "Segoe UI"),
    ("'Consolas', 'Courier New', monospace", "Consolas, Courier New"),
    ("'Cascadia Code', 'Consolas', monospace", "Cascadia Code, Consolas"),
    ("ui-monospace, monospace", "ui-monospace"),
];

/// `fontDisplay` choices.
pub const DISPLAY_FONTS: [&str; 4] =
    ["'Ndot', monospace", "'Geist', sans-serif", "'Segoe UI', 'Geist', sans-serif", "system-ui, sans-serif"];
/// `fontBody` choices.
pub const BODY_FONTS: [&str; 4] =
    ["'Geist', sans-serif", "'Segoe UI', 'Geist', sans-serif", "system-ui, sans-serif", "'Ndot', monospace"];
/// `fontMono` choices.
pub const MONO_FONTS: [&str; 3] =
    ["'Consolas', 'Courier New', monospace", "'Cascadia Code', 'Consolas', monospace", "ui-monospace, monospace"];

/// The font field names paired with their choices, as the record stores them.
pub const FONT_FIELDS: [(&str, &[&str]); 3] = [
    ("fontDisplay", &DISPLAY_FONTS),
    ("fontBody", &BODY_FONTS),
    ("fontMono", &MONO_FONTS),
];

/// The five `#rrggbb` fields.
pub const HEX_FIELDS: [&str; 5] = ["accent", "statusOk", "statusWarn", "statusError", "statusInfo"];

/// The seven `"r, g, b"` fields.
pub const RGB_FIELDS: [&str; 7] =
    ["bgBase", "fgRgb", "onAccentRgb", "bgElevRgb", "scrimRgb", "surfaceRgb", "surfaceDeepRgb"];

/// The enumerated string fields (`cardColorMode`, `mgLayout`, `folderIcons`) and their values.
pub const ENUM_FIELDS: [(&str, &[&str]); 3] = [
    ("cardColorMode", &["single", "palette"]),
    ("mgLayout", &["bare", "panel", "pills"]),
    ("folderIcons", &["color", "mono"]),
];

/// The motion profile field and its values.
pub const MOTION_FIELD: &str = "motionProfile";
pub const MOTION_PROFILES: [&str; 3] = ["responsive", "balanced", "fluid"];

/// The per-theme boolean module look option the Look pane edits.
pub const AVATAR_COLOR_FIELD: &str = "avatarColor";

/// Every colour a user can edit besides the palette and the tint map; `inkDepth` is the one
/// numeric token the legacy `colorOverrides` shape also carries.
pub const COLOR_FIELDS: [&str; 13] = [
    "accent", "statusOk", "statusWarn", "statusError", "statusInfo",
    "bgBase", "fgRgb", "onAccentRgb", "bgElevRgb", "scrimRgb", "surfaceRgb", "surfaceDeepRgb", "inkDepth",
];

/// The group of the Look pane a numeric token is drawn in, in panel order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliderGroup {
    TransparencyAndBlur,
    GlassOptics,
    LightShadowBorder,
    Geometry,
    Ink,
    Motion,
    Hidden,
}

/// One numeric token: what it clamps to, what the slider offers, how it rounds and where it lives.
///
/// `min..=max` is the schema range the record accepts; `ui_min..=ui_max` is the range the slider
/// offers (a narrower one for values the desk never needs to reach, e.g. `radiusStrip` is a pill
/// at `>= 64` but stores `999`).
#[derive(Clone, Copy, Debug)]
pub struct NumFieldSpec {
    pub field: &'static str,
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub ui_min: f64,
    pub ui_max: f64,
    pub step: f64,
    pub round: bool,
    pub group: SliderGroup,
}

const fn num(
    field: &'static str,
    label: &'static str,
    min: f64,
    max: f64,
    ui_min: f64,
    ui_max: f64,
    step: f64,
    round: bool,
    group: SliderGroup,
) -> NumFieldSpec {
    NumFieldSpec { field, label, min, max, ui_min, ui_max, step, round, group }
}

/// Every numeric token of schema v6: the fifteen v5 tokens, then the seven v6 optical tokens.
pub const NUM_FIELD_SPECS: &[NumFieldSpec] = &[
    num("glassOpacity", "Плотность карточек", 0.0, 1.0, 0.0, 1.0, 0.02, false, SliderGroup::TransparencyAndBlur),
    num("blur", "Размытие карточек", 0.0, 48.0, 0.0, 36.0, 2.0, true, SliderGroup::TransparencyAndBlur),
    num("glassGrain", "Зерно", 0.0, 1.0, 0.0, 1.0, 0.02, false, SliderGroup::LightShadowBorder),
    num("glassSheen", "Блик", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::LightShadowBorder),
    num("glassRim", "Светлый ободок", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::LightShadowBorder),
    num("glassDepth", "Тёмная кромка", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::LightShadowBorder),
    num("borderOpacity", "Контур рамки", 0.0, 0.4, 0.0, 0.4, 0.02, false, SliderGroup::LightShadowBorder),
    num("glassShadow", "Тень", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::LightShadowBorder),
    num("shadowOffset", "Сдвиг тени", 0.0, 24.0, 0.0, 24.0, 1.0, true, SliderGroup::LightShadowBorder),
    num("surfaceTint", "Оттенок раскрытых окон", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::LightShadowBorder),
    num("radiusCard", "Скругление углов", 0.0, 32.0, 0.0, 28.0, 2.0, true, SliderGroup::Geometry),
    num("radiusSurface", "Скругление окон", 0.0, 48.0, 0.0, 48.0, 2.0, true, SliderGroup::Hidden),
    num("radiusStrip", "Скругление полос", 0.0, 999.0, 0.0, 64.0, 2.0, true, SliderGroup::Geometry),
    num("inkDepth", "Контраст авто-текста", 0.15, 0.38, 0.15, 0.38, 0.01, false, SliderGroup::Ink),
    num("motionScale", "Длительность анимаций", 0.0, 3.0, 0.0, 2.0, 0.05, false, SliderGroup::Motion),
    num("surfaceOpacity", "Плотность панелей", 0.0, 1.0, 0.0, 1.0, 0.02, false, SliderGroup::TransparencyAndBlur),
    num("surfaceBlur", "Размытие панелей", 0.0, 48.0, 0.0, 36.0, 2.0, true, SliderGroup::TransparencyAndBlur),
    num("glassRefraction", "Преломление (линза)", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::GlassOptics),
    num("glassDispersion", "Хроматические аберрации", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::GlassOptics),
    num("glassBevel", "Ширина фаски", 4.0, 48.0, 4.0, 48.0, 2.0, true, SliderGroup::GlassOptics),
    num("glassSpecular", "Стеклянный блик", 0.0, 1.0, 0.0, 1.0, 0.05, false, SliderGroup::GlassOptics),
    num("glassVibrancy", "Насыщенность фона", 0.5, 2.0, 0.5, 2.0, 0.05, false, SliderGroup::GlassOptics),
];

/// The specs of one slider group, in schema order.
pub fn slider_specs(group: SliderGroup) -> impl Iterator<Item = &'static NumFieldSpec> {
    NUM_FIELD_SPECS.iter().filter(move |spec| spec.group == group)
}

/// Every scalar field stored in `themeOverrides[id]` for a built-in theme, so a slider, font,
/// enum or colour edit survives switching themes and the auto-save (`r[theme.per-theme-colors]`).
///
/// This is all five hex fields, all seven RGB fields, all twenty-two numeric tokens, the three
/// font stacks, the three enums and the motion profile.
pub const OVERRIDE_SCALAR_FIELDS: [&str; 41] = [
    "accent", "statusOk", "statusWarn", "statusError", "statusInfo",
    "bgBase", "fgRgb", "onAccentRgb", "bgElevRgb", "scrimRgb", "surfaceRgb", "surfaceDeepRgb",
    "glassOpacity", "blur", "glassGrain", "glassSheen", "glassRim", "glassDepth", "borderOpacity",
    "glassShadow", "shadowOffset", "surfaceTint", "radiusCard", "radiusSurface", "radiusStrip",
    "inkDepth", "motionScale",
    "surfaceOpacity", "surfaceBlur", "glassRefraction", "glassDispersion", "glassBevel",
    "glassSpecular", "glassVibrancy",
    "fontDisplay", "fontBody", "fontMono",
    "cardColorMode", "mgLayout", "folderIcons",
    MOTION_FIELD,
];

/// The override field list as a vector, for callers that merge records dynamically.
pub fn override_scalar_fields() -> Vec<&'static str> {
    OVERRIDE_SCALAR_FIELDS.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_numeric_token_is_unique_and_covers_all_schema_families() {
        assert_eq!(NUM_FIELD_SPECS.len(), 22);
        for (index, spec) in NUM_FIELD_SPECS.iter().enumerate() {
            assert!(
                NUM_FIELD_SPECS[index + 1..].iter().all(|other| other.field != spec.field),
                "duplicate numeric token {}",
                spec.field
            );
            assert!(spec.min <= spec.max, "{} range is inverted", spec.field);
            assert!(spec.ui_min <= spec.ui_max, "{} UI range is inverted", spec.field);
            assert!(spec.step > 0.0, "{} needs a positive step", spec.field);
            assert!(spec.min <= spec.ui_min && spec.ui_max <= spec.max, "{} UI range escapes the schema", spec.field);
        }
    }

    #[test]
    fn the_slider_groups_partition_the_numeric_tokens() {
        let grouped: usize = [
            SliderGroup::TransparencyAndBlur,
            SliderGroup::GlassOptics,
            SliderGroup::LightShadowBorder,
            SliderGroup::Geometry,
            SliderGroup::Ink,
            SliderGroup::Motion,
            SliderGroup::Hidden,
        ]
        .into_iter()
        .map(|group| slider_specs(group).count())
        .sum();
        assert_eq!(grouped, NUM_FIELD_SPECS.len());
        assert_eq!(slider_specs(SliderGroup::Hidden).count(), 1, "only `radiusSurface` is hidden");
        assert_eq!(slider_specs(SliderGroup::GlassOptics).count(), 5);
    }

    #[test]
    fn the_override_list_carries_every_scalar_field_exactly_once() {
        let declared: Vec<&str> = HEX_FIELDS
            .iter()
            .copied()
            .chain(RGB_FIELDS.iter().copied())
            .chain(NUM_FIELD_SPECS.iter().map(|spec| spec.field))
            .chain(FONT_FIELDS.iter().map(|(field, _)| *field))
            .chain(ENUM_FIELDS.iter().map(|(field, _)| *field))
            .chain(std::iter::once(MOTION_FIELD))
            .collect();
        assert_eq!(declared.len(), OVERRIDE_SCALAR_FIELDS.len());
        for field in &declared {
            assert!(OVERRIDE_SCALAR_FIELDS.contains(field), "override list is missing {field}");
            assert_eq!(
                declared.iter().filter(|other| *other == field).count(),
                OVERRIDE_SCALAR_FIELDS.iter().filter(|other| *other == field).count(),
                "{field} must appear once"
            );
        }
    }

    #[test]
    fn the_palette_and_geometry_tables_agree_with_the_slots() {
        assert_eq!(SEA_PALETTE.len(), PALETTE_SLOTS.len());
        assert!(SEA_PALETTE.iter().zip(PALETTE_SLOTS).all(|((slot, _), named)| *slot == named));
        assert_eq!(PRESET_GEOMETRY.len(), 5);
        for (stack, families) in FONT_STACKS {
            assert!(!families.is_empty(), "{stack} needs a family list");
        }
        for (field, options) in FONT_FIELDS {
            assert!(!options.is_empty(), "{field} needs choices");
        }
        assert_eq!(COLOR_FIELDS.len(), 13);
    }
}
