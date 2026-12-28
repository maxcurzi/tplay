//! Subtitle text normalization helpers for ASS and SRT dialogue payloads.
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleEntry {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

/// Extracts plain display text from an ASS dialogue line in either FFmpeg's
/// `avcodec_decode_subtitle2` format (`ReadOrder,Layer,Style,Name,ML,MR,MV,Effect,Text`)
/// or a full `Dialogue: Layer,Start,End,Style,Name,ML,MR,MV,Effect,Text` line.
pub fn parse_ass_dialogue(raw: &str) -> String {
    let trimmed = raw.trim();
    let payload = if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
        rest.splitn(10, ',').nth(9).unwrap_or("")
    } else {
        trimmed.splitn(9, ',').nth(8).unwrap_or(trimmed)
    };
    let normalized = payload
        .replace("\\N", " ")
        .replace("\\n", " ")
        .replace("\\h", " ");
    let without_braces = strip_ass_braces(&normalized);
    strip_formatting(&without_braces)
}

fn strip_ass_braces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Strips inline HTML tags (`<i>`, `</i>`), ASS override tags (`{\...}`), and
/// common HTML entities, collapsing runs of whitespace.
pub fn strip_formatting(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '<' => {
                while let Some(c) = chars.next() {
                    if c == '>' {
                        break;
                    }
                }
            }
            '{' if chars.peek() == Some(&'\\') => {
                while let Some(c) = chars.next() {
                    if c == '}' {
                        break;
                    }
                }
            }
            '&' => {
                let entity: String = chars.by_ref().take_while(|&c| c != ';').collect();
                result.push(match entity.as_str() {
                    "nbsp" => ' ',
                    "lt" => '<',
                    "gt" => '>',
                    "amp" => '&',
                    "quot" => '"',
                    _ => {
                        result.push('&');
                        result.push_str(&entity);
                        continue;
                    }
                });
            }
            _ => result.push(ch),
        }
    }

    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ass_dialogue_readorder_and_full_dialogue() {
        assert_eq!(
            parse_ass_dialogue("0,0,Default,,0,0,0,,{\\i1}First\\Nline{\\i0}, <b>here</b>!"),
            "First line, here!"
        );
        assert_eq!(
            parse_ass_dialogue("Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,Second, track"),
            "Second, track"
        );
        assert_eq!(parse_ass_dialogue("Plain &amp; simple"), "Plain & simple");
    }
}
