//! TDLib text entities to Rune spans and links. Offsets from TDLib are UTF-16 code units, while
//! Rune's spans and links use UTF-8 byte offsets; this is the one conversion in the path.

use rune::{Color, Link, Span, TextStyle};
use serde_json::Value;

/// Everything the message text draws: styled ranges, pressable links, strikes and spoiler flag.
#[derive(Default)]
pub struct Formatted {
    pub spans: Vec<Span>,
    pub links: Vec<Link>,
    pub strikes: Vec<(usize, usize)>,
    pub has_spoiler: bool,
}

/// The UTF-8 byte offset of UTF-16 code unit `unit`.
fn byte_of_utf16(text: &str, unit: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        if utf16 >= unit {
            break;
        }
        utf16 += ch.len_utf16();
        utf8 += ch.len_utf8();
    }
    utf8.min(text.len())
}

fn link_url(entity: &Value, raw: &str) -> Option<String> {
    match entity["kind"].as_str()? {
        "textUrl" | "url" => {
            let value = entity["url"].as_str().unwrap_or(raw).trim();
            if value.is_empty() {
                return None;
            }
            if value.starts_with("http://") || value.starts_with("https://") || value.starts_with("tg://") {
                Some(value.to_string())
            } else if value.split_once(':').is_some_and(|(scheme, _)| !scheme.is_empty()) {
                // javascript:, data:, … are never navigable.
                None
            } else {
                Some(format!("https://{value}"))
            }
        }
        "emailAddress" => Some(format!("mailto:{raw}")),
        "phoneNumber" => Some(format!("tel:{raw}")),
        "mention" => {
            let handle = raw.trim().trim_start_matches('@');
            if !handle.is_empty() && handle.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                Some(format!("tg://resolve?domain={handle}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Builds the spans and links for `text`'s `entities`. Nested entities keep their union,
/// unknown kinds stay plain text, offsets clamp to `text`, and unrevealed spoilers mask text
/// colour behind a tinted block until clicked.
pub fn format(
    text: &str,
    entities: Option<&[Value]>,
    ink: Color,
    accent: Color,
    mono: TextStyle,
    reveal_spoilers: bool,
) -> Formatted {
    let mut out = Formatted::default();
    let Some(entities) = entities else { return out };
    for entity in entities {
        let offset = entity["offset"].as_u64().unwrap_or(0) as usize;
        let length = entity["length"].as_u64().unwrap_or(0) as usize;
        let start = byte_of_utf16(text, offset);
        let end = byte_of_utf16(text, offset + length);
        if start >= end {
            continue;
        }
        let raw = &text[start..end];
        let kind = entity["kind"].as_str().unwrap_or_default();
        let span = match kind {
            "bold" => Span::new(start, end).bold(),
            "italic" => Span::new(start, end).italic(),
            "underline" => Span::new(start, end).underline(ink),
            "strikethrough" => {
                out.strikes.push((start, end));
                Span::new(start, end)
            }
            "code" | "pre" | "preCode" => Span::new(start, end).mono().bg(ink.alpha(0.12), 4.0),
            "spoiler" => {
                out.has_spoiler = true;
                if reveal_spoilers {
                    Span::new(start, end).bg(ink.alpha(0.10), 3.0)
                } else {
                    Span::new(start, end).color(ink.alpha(0.0)).bg(ink.alpha(0.32), 3.0)
                }
            }
            "blockQuote" | "expandableBlockQuote" => Span::new(start, end).italic().bg(ink.alpha(0.08), 4.0),
            "textUrl" | "url" | "emailAddress" | "phoneNumber" => Span::new(start, end).color(accent).underline(accent.alpha(0.75)),
            "mention" | "mentionName" | "hashtag" | "cashtag" | "botCommand" => Span::new(start, end).color(accent),
            _ => continue,
        };
        if let Some(url) = link_url(entity, raw) {
            out.links.push(Link::new(start..end, url));
        }
        out.spans.push(span);
    }
    let _ = mono;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf16_offsets_become_utf8_bytes() {
        let text = "Привет 🙂!";
        assert_eq!(byte_of_utf16(text, 0), 0);
        assert_eq!(byte_of_utf16(text, 6), 12);
        assert_eq!(byte_of_utf16(text, 10), 18);
        assert_eq!(byte_of_utf16(text, 99), text.len());
    }

    #[test]
    fn entities_map_to_spans_links_strikes_and_spoiler() {
        let text = "bold link strike @durov";
        let entities = vec![
            json!({ "kind": "bold", "offset": 0, "length": 4 }),
            json!({ "kind": "textUrl", "offset": 5, "length": 4, "url": "https://example.test" }),
            json!({ "kind": "strikethrough", "offset": 10, "length": 6 }),
            json!({ "kind": "spoiler", "offset": 0, "length": 4 }),
            json!({ "kind": "mention", "offset": 17, "length": 6 }),
            json!({ "kind": "unknown", "offset": 0, "length": 1 }),
        ];
        let formatted = format(text, Some(&entities), Color::WHITE, Color::WHITE, TextStyle::new(13.0, 400.0), false);
        assert_eq!(formatted.spans.len(), 5);
        assert_eq!(formatted.links.len(), 2);
        assert!(formatted.has_spoiler);
        assert_eq!(formatted.strikes, vec![(10, 16)]);
    }

    #[test]
    fn a_bare_url_gets_https_and_a_script_scheme_is_refused() {
        let entities = vec![
            json!({ "kind": "url", "offset": 0, "length": 10, "url": "example.test" }),
            json!({ "kind": "url", "offset": 11, "length": 12, "url": "javascript:alert(1)" }),
            json!({ "kind": "textUrl", "offset": 24, "length": 4, "url": "tg://resolve?domain=unidtk" }),
        ];
        let formatted = format("example.test javascript:alert(1) open", Some(&entities), Color::WHITE, Color::WHITE, TextStyle::new(13.0, 400.0), true);
        assert_eq!(formatted.links.len(), 2);
        assert_eq!(link_url(&entities[2], "open").as_deref(), Some("tg://resolve?domain=unidtk"));
    }
}
