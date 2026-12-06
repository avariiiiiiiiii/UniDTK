//! TDLib text entities to Rune spans and links. Offsets from TDLib are UTF-16 code units, while
//! Rune's spans and links use UTF-8 byte offsets; this is the one conversion in the path.

use rune::{Color, Link, Span, TextStyle};
use serde_json::Value;

/// Everything the message text draws: styled ranges, pressable links and strikes.
#[derive(Default)]
pub struct Formatted {
    pub spans: Vec<Span>,
    pub links: Vec<Link>,
    pub strikes: Vec<(usize, usize)>,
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
            if value.starts_with("http://") || value.starts_with("https://") {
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
        _ => None,
    }
}

/// Builds the spans and links for `text`'s `entities`, as the old `tgBuildFormattedHtml` did:
/// nested entities keep their union (a link inside bold is both bold and a link), an unknown
/// kind is left as plain text, and every offset is clamped to the text.
pub fn format(text: &str, entities: Option<&[Value]>, ink: Color, mono: TextStyle) -> Formatted {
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
            "code" | "pre" | "preCode" => Span::new(start, end).mono().bg(ink.alpha(0.12), 3.0),
            "spoiler" => Span::new(start, end).bg(ink.alpha(0.18), 2.0),
            "blockQuote" | "expandableBlockQuote" => Span::new(start, end).bg(ink.alpha(0.08), 3.0),
            "textUrl" | "url" | "emailAddress" | "phoneNumber" => Span::new(start, end).underline(ink),
            "mention" | "mentionName" | "hashtag" | "cashtag" | "botCommand" => Span::new(start, end).color(ink.alpha(0.85)),
            _ => continue,
        };
        if let Some(url) = link_url(entity, raw) {
            out.links.push(Link::new(start..end, url));
        }
        out.spans.push(span);
    }
    let _ = (ink, mono);
    out
}
