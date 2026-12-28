//! Text shaping, line breaking, caching, spans, decorations, cursors and runs.

pub(crate) mod box_decos;
pub(crate) mod cache;
pub(crate) use rune_text_types::case;
pub(crate) mod columns;
pub(crate) mod cursor;
pub(crate) mod decorations;
pub(crate) mod hash;
pub(crate) mod id;
pub(crate) mod indent;
pub(crate) mod inline_fit;
pub(crate) mod justify;
pub(crate) mod line_break;
pub(crate) mod line_metrics;
pub(crate) mod ltr_units;
pub(crate) mod mono_cells;
pub(crate) mod pill_chips;
pub(crate) mod pretty;
pub(crate) mod rich;
pub(crate) mod run;
pub(crate) mod shape;
pub(crate) mod shape_styles;
pub(crate) mod shaper_gauge;
pub(crate) mod span;
pub(crate) use rune_text_types::span::map as span_map;
pub(crate) mod symbol_spacing;
pub(crate) mod tabular;
pub(crate) mod underline;
