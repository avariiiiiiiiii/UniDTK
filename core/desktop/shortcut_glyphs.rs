//! Minimal fallback SVG glyphs by shortcut kind (`folder`, `url`, `app`, `file`), used only
//! while a shortcut's real Windows icon or website favicon is loading or unavailable.

const FOLDER: &str = "<svg width=\"22\" height=\"22\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M4 20h16a2 2 0 002-2V8a2 2 0 00-2-2h-7l-2-2H4a2 2 0 00-2 2v12a2 2 0 002 2z\"/><circle cx=\"12\" cy=\"13\" r=\"1\" fill=\"currentColor\" stroke=\"none\"/></svg>";
const URL: &str = "<svg width=\"22\" height=\"22\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><circle cx=\"12\" cy=\"12\" r=\"9\"/><path d=\"M2 12h20\"/><path d=\"M12 3a15 15 0 014 9 15 15 0 01-4 9 15 15 0 01-4-9 15 15 0 014-9z\"/></svg>";
const APP: &str = "<svg width=\"22\" height=\"22\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"4\" y=\"4\" width=\"16\" height=\"16\" rx=\"4\"/><polygon points=\"10,8 16,12 10,16\" fill=\"currentColor\" stroke=\"none\"/></svg>";
const FILE: &str = "<svg width=\"22\" height=\"22\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z\"/><polyline points=\"14 2 14 8 20 8\"/><circle cx=\"12\" cy=\"14\" r=\"1\" fill=\"currentColor\" stroke=\"none\"/></svg>";

/// Fallback icon for a shortcut of kind `kind` (`folder`, `url`, `app`, `file`).
pub fn icon_for(_name: &str, kind: &str) -> &'static str {
    match kind {
        "folder" => FOLDER,
        "url" => URL,
        "app" | "exe" | "lnk" => APP,
        _ => FILE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_map_to_four_clean_fallback_glyphs() {
        assert_eq!(icon_for("Мои документы", "folder"), FOLDER);
        assert_eq!(icon_for("ChatGPT", "url"), URL);
        assert_eq!(icon_for("Calculator", "app"), APP);
        assert_eq!(icon_for("notes.txt", "file"), FILE);
        for svg in [FOLDER, URL, APP, FILE] {
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
        }
    }
}
