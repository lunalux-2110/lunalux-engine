//! A very small JSON *object* writer, sized for one line at a time.
//!
//! Hand-rolled for the reason `lunalux-timelab`'s writer and Probe's
//! `render_json` already are (conventions.md: "when in doubt, build our
//! own"): this crate only ever *writes* JSON, one flat-ish object per
//! line, and a serialization dependency would buy nothing these ~150
//! lines don't.
//!
//! The shape it enforces is JSON Lines: [`Line::object`] opens an object,
//! fields are appended in insertion order, and [`Line::finish`] closes it
//! and adds the newline. Key order is therefore stable, so two runs of the
//! same tool diff cleanly against each other.
//!
//! Everything here runs on the writer thread, never on a producer — see
//! the crate docs on where the cost of logging is allowed to land.

use std::fmt::Write as _;

/// One JSON Lines record under construction.
///
/// Reused across records: [`Line::object`] clears the buffer, so a writer
/// thread pays one allocation for the buffer and then none.
#[derive(Debug, Default)]
pub struct Line {
    out: String,
    /// Whether the object currently being written already has a field, so
    /// the separating comma goes in front of the next one.
    has_field: bool,
    /// Depth of nested objects, so [`Line::finish`] can close them all and
    /// a caller that forgets an [`Line::end_object`] still emits valid
    /// JSON rather than a truncated line.
    depth: usize,
}

impl Line {
    pub fn new() -> Line {
        Line::default()
    }

    /// Starts a fresh record, discarding anything half-written.
    pub fn object(&mut self, kind: &str) -> &mut Line {
        self.out.clear();
        self.has_field = false;
        self.depth = 0;
        self.out.push('{');
        // `kind` is first in every record on purpose: a reader that only
        // wants one sort of line can decide from the first field.
        self.str("kind", kind)
    }

    /// Opens a nested object under `key`. Close it with [`Line::end_object`].
    pub fn begin_object(&mut self, key: &str) -> &mut Line {
        self.key(key);
        self.out.push('{');
        self.has_field = false;
        self.depth += 1;
        self
    }

    pub fn end_object(&mut self) -> &mut Line {
        self.out.push('}');
        self.has_field = true;
        self.depth = self.depth.saturating_sub(1);
        self
    }

    pub fn str(&mut self, key: &str, value: &str) -> &mut Line {
        self.key(key);
        escape_into(&mut self.out, value);
        self
    }

    /// A string field, or JSON `null` when there is nothing to say.
    pub fn opt_str(&mut self, key: &str, value: Option<&str>) -> &mut Line {
        match value {
            Some(v) => self.str(key, v),
            None => self.null(key),
        }
    }

    pub fn u64(&mut self, key: &str, value: u64) -> &mut Line {
        self.key(key);
        let _ = write!(self.out, "{value}");
        self
    }

    pub fn i64(&mut self, key: &str, value: i64) -> &mut Line {
        self.key(key);
        let _ = write!(self.out, "{value}");
        self
    }

    pub fn opt_u64(&mut self, key: &str, value: Option<u64>) -> &mut Line {
        match value {
            Some(v) => self.u64(key, v),
            None => self.null(key),
        }
    }

    pub fn opt_i64(&mut self, key: &str, value: Option<i64>) -> &mut Line {
        match value {
            Some(v) => self.i64(key, v),
            None => self.null(key),
        }
    }

    /// A float. Non-finite becomes `null`, because JSON has neither NaN
    /// nor infinity and a reader on another machine should not have to
    /// guess what `NaN` was meant to be.
    pub fn f64(&mut self, key: &str, value: f64) -> &mut Line {
        if !value.is_finite() {
            return self.null(key);
        }
        self.key(key);
        let _ = write!(self.out, "{value}");
        self
    }

    pub fn bool(&mut self, key: &str, value: bool) -> &mut Line {
        self.key(key);
        self.out.push_str(if value { "true" } else { "false" });
        self
    }

    pub fn null(&mut self, key: &str) -> &mut Line {
        self.key(key);
        self.out.push_str("null");
        self
    }

    /// An array of strings — the one array shape this crate writes
    /// (interface addresses, and a tool's argv).
    pub fn str_array<S: AsRef<str>>(
        &mut self,
        key: &str,
        values: impl IntoIterator<Item = S>,
    ) -> &mut Line {
        self.key(key);
        self.out.push('[');
        let mut first = true;
        for value in values {
            if !first {
                self.out.push(',');
            }
            first = false;
            escape_into(&mut self.out, value.as_ref());
        }
        self.out.push(']');
        self
    }

    /// Closes every open object and returns the record with its newline.
    pub fn finish(&mut self) -> &str {
        for _ in 0..self.depth {
            self.out.push('}');
        }
        self.depth = 0;
        self.out.push_str("}\n");
        &self.out
    }

    fn key(&mut self, key: &str) {
        if self.has_field {
            self.out.push(',');
        }
        self.has_field = true;
        escape_into(&mut self.out, key);
        self.out.push(':');
    }
}

/// Appends `s` as a double-quoted, escaped JSON string literal.
///
/// Free-text values reach this file from an SDP session name, an operator's
/// stream label and a device's error message, any of which may contain
/// quotes or control characters. One unescaped byte would break the whole
/// line for the machine the file was carried to, so nothing is written
/// without going through here.
pub fn escape_into(out: &mut String, s: &str) {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_starts_with_its_kind_and_ends_with_a_newline() {
        let mut line = Line::new();
        line.object("tick").u64("elapsed_ms", 1000);
        assert_eq!(line.finish(), "{\"kind\":\"tick\",\"elapsed_ms\":1000}\n");
    }

    #[test]
    fn nested_objects_close_in_order() {
        let mut line = Line::new();
        line.object("tick")
            .begin_object("rx")
            .u64("packets", 5)
            .u64("bytes", 60)
            .end_object()
            .bool("ok", true);
        assert_eq!(
            line.finish(),
            "{\"kind\":\"tick\",\"rx\":{\"packets\":5,\"bytes\":60},\"ok\":true}\n"
        );
    }

    #[test]
    fn an_unclosed_object_still_produces_valid_json() {
        let mut line = Line::new();
        line.object("tick").begin_object("rx").u64("packets", 5);
        assert_eq!(
            line.finish(),
            "{\"kind\":\"tick\",\"rx\":{\"packets\":5}}\n"
        );
    }

    #[test]
    fn free_text_cannot_break_the_line() {
        let mut line = Line::new();
        line.object("event")
            .str("message", "he said \"no\"\nthen left");
        let text = line.finish().to_string();
        assert_eq!(
            text,
            "{\"kind\":\"event\",\"message\":\"he said \\\"no\\\"\\nthen left\"}\n"
        );
        // Whatever escaping did, the record is still exactly one line —
        // which is the whole contract of JSON Lines.
        assert_eq!(text.matches('\n').count(), 1);
    }

    #[test]
    fn control_characters_become_unicode_escapes() {
        let mut out = String::new();
        escape_into(&mut out, "\u{1}");
        assert_eq!(out, "\"\\u0001\"");
    }

    #[test]
    fn non_finite_floats_are_null_because_json_has_no_nan() {
        let mut line = Line::new();
        line.object("tick")
            .f64("a", f64::NAN)
            .f64("b", f64::INFINITY)
            .f64("c", 1.5);
        assert_eq!(
            line.finish(),
            "{\"kind\":\"tick\",\"a\":null,\"b\":null,\"c\":1.5}\n"
        );
    }

    #[test]
    fn reusing_a_line_discards_the_previous_record() {
        let mut line = Line::new();
        line.object("first").u64("n", 1);
        line.finish();
        line.object("second").u64("n", 2);
        assert_eq!(line.finish(), "{\"kind\":\"second\",\"n\":2}\n");
    }

    #[test]
    fn string_arrays_escape_their_elements() {
        let mut line = Line::new();
        line.object("header")
            .str_array("addresses", ["10.0.0.2", "a\"b"]);
        assert_eq!(
            line.finish(),
            "{\"kind\":\"header\",\"addresses\":[\"10.0.0.2\",\"a\\\"b\"]}\n"
        );
    }
}
