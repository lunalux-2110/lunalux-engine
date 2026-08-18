//! A tiny helper for the hand-rolled JSON this crate writes (no `serde`
//! dependency — `cmd_stats::render_json` set that precedent). The only bit
//! worth sharing is string escaping: numbers and struct field names are
//! written literally everywhere else, but free-text values (an SDP session
//! name, in `probe live`'s stats lines) can contain quotes or control
//! characters and must not be allowed to break the output.

use std::fmt::Write as _;

/// A double-quoted, escaped JSON string literal for `s`.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_strings_round_trip_unchanged_but_quoted() {
        assert_eq!(escape("SDI 1"), "\"SDI 1\"");
    }

    #[test]
    fn quotes_backslashes_and_control_characters_are_escaped() {
        assert_eq!(escape("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
        assert_eq!(escape("\u{1}"), "\"\\u0001\"");
    }
}
