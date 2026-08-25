//! The small TOML subset LunaLux's configuration file is written in.
//!
//! # Why this is here rather than a dependency
//!
//! The workspace has no TOML parser, and adding one means `toml` plus
//! `serde` plus derive macros — the largest dependency the tree would have
//! taken on, for the smallest surface in it. The project's stated
//! preference is to build our own when a format is small and stable
//! (`conventions.md`), and it has already done exactly that for pcap and
//! for the NMOS HTTP client; `serde_json` was accepted for the opposite
//! case, *parsing what a device sends us*, where the shape is someone
//! else's to change.
//!
//! This file is neither: LunaLux writes it, LunaLux reads it, and the
//! schema is six tables of scalars. What that needs is comments,
//! whitespace, `[table]` headers, and `key = value` for strings, integers
//! and booleans. Anything outside that subset — arrays, inline tables,
//! dates, multi-line strings, dotted keys — is not silently mis-read: it
//! is refused by line number, saying what was found and what is accepted,
//! which is the behaviour an operator hand-editing the file needs anyway.
//!
//! If the file ever grows a shape this cannot express, that is the moment
//! to reach for the dependency, not before.

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// One scalar from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Integer(i64),
    Boolean(bool),
}

impl Value {
    /// What to call this in a message to a person.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::String(_) => "text",
            Value::Integer(_) => "a whole number",
            Value::Boolean(_) => "true or false",
        }
    }
}

/// What went wrong reading the file, and where.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {message}")]
pub struct TomlError {
    /// 1-based line number, so it matches what an editor shows.
    pub line: usize,
    pub message: String,
}

impl TomlError {
    fn at(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

/// A parsed document: tables of scalars, plus the keys that sat above the
/// first `[table]` header, which live under the empty table name.
///
/// Ordered (`BTreeMap`) so that error messages and the unknown-key report
/// come out the same way every time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Document {
    tables: BTreeMap<String, BTreeMap<String, Value>>,
}

impl Document {
    /// Reads the subset described in this module's docs.
    pub fn parse(text: &str) -> Result<Self, TomlError> {
        let mut doc = Document::default();
        let mut table = String::new();
        doc.tables.entry(String::new()).or_default();

        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let content = strip_comment(raw).trim();
            if content.is_empty() {
                continue;
            }
            if let Some(rest) = content.strip_prefix('[') {
                let name = rest
                    .strip_suffix(']')
                    .ok_or_else(|| TomlError::at(line, "a table header must end with `]`."))?;
                let name = name.trim();
                if name.starts_with('[') {
                    return Err(TomlError::at(
                        line,
                        "arrays of tables are not part of LunaLux's configuration format.",
                    ));
                }
                if name.is_empty() || !name.chars().all(is_bare_key_char) {
                    return Err(TomlError::at(
                        line,
                        format!(
                            "`{name}` is not a table name LunaLux understands — expected a \
                             plain name like `[network]`."
                        ),
                    ));
                }
                table = name.to_string();
                doc.tables.entry(table.clone()).or_default();
                continue;
            }
            let (key, value) = split_assignment(content, line)?;
            let value = parse_value(value, line)?;
            doc.tables
                .entry(table.clone())
                .or_default()
                .insert(key, value);
        }
        Ok(doc)
    }

    /// The value at `table.key`, if the file set one.
    pub fn get(&self, table: &str, key: &str) -> Option<&Value> {
        self.tables.get(table).and_then(|t| t.get(key))
    }

    /// Every `table.key` in the document, in a stable order — how a reader
    /// finds the keys it did *not* recognise.
    pub fn keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (table, entries) in &self.tables {
            for key in entries.keys() {
                out.push(if table.is_empty() {
                    key.clone()
                } else {
                    format!("{table}.{key}")
                });
            }
        }
        out
    }
}

/// Builds a document to write out, keeping tables and keys in the order
/// they were added and carrying the comments that explain them.
///
/// The comments are the point: this file is meant to be opened by a person
/// wondering what a setting does, so every table it writes is introduced in
/// a sentence rather than left as a bare name.
#[derive(Debug, Default)]
pub struct Writer {
    out: String,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    /// A `#` comment block. Each line is written as its own comment.
    pub fn comment(&mut self, text: &str) -> &mut Self {
        for line in text.lines() {
            if line.is_empty() {
                self.out.push_str("#\n");
            } else {
                let _ = writeln!(self.out, "# {line}");
            }
        }
        self
    }

    pub fn blank(&mut self) -> &mut Self {
        self.out.push('\n');
        self
    }

    pub fn table(&mut self, name: &str) -> &mut Self {
        let _ = writeln!(self.out, "[{name}]");
        self
    }

    pub fn string(&mut self, key: &str, value: &str) -> &mut Self {
        let _ = writeln!(self.out, "{key} = {}", quote(value));
        self
    }

    pub fn integer(&mut self, key: &str, value: i64) -> &mut Self {
        let _ = writeln!(self.out, "{key} = {value}");
        self
    }

    #[allow(dead_code)] // Part of the writer's shape; the schema has no
                        // boolean today and the parser accepts one.
    pub fn boolean(&mut self, key: &str, value: bool) -> &mut Self {
        let _ = writeln!(self.out, "{key} = {value}");
        self
    }

    pub fn finish(self) -> String {
        self.out
    }
}

/// TOML basic-string quoting, for the escapes [`parse_value`] accepts.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Everything before an unquoted `#`.
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..index],
            _ => {}
        }
    }
    line
}

fn is_bare_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

/// Splits `key = value`, rejecting the key shapes this subset does not
/// carry rather than guessing at them.
fn split_assignment(content: &str, line: usize) -> Result<(String, &str), TomlError> {
    let Some((key, value)) = content.split_once('=') else {
        return Err(TomlError::at(
            line,
            format!("`{content}` is not a setting — expected `name = value`."),
        ));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(TomlError::at(line, "this setting has no name."));
    }
    if key.contains('.') {
        return Err(TomlError::at(
            line,
            format!(
                "`{key}` uses a dotted key; LunaLux's configuration puts settings under a \
                 `[table]` header instead."
            ),
        ));
    }
    if !key.chars().all(is_bare_key_char) {
        return Err(TomlError::at(
            line,
            format!("`{key}` is not a setting name LunaLux understands."),
        ));
    }
    Ok((key.to_string(), value.trim()))
}

fn parse_value(text: &str, line: usize) -> Result<Value, TomlError> {
    match text {
        "" => Err(TomlError::at(line, "this setting has no value.")),
        "true" => Ok(Value::Boolean(true)),
        "false" => Ok(Value::Boolean(false)),
        _ if text.starts_with('"') => parse_string(text, line),
        _ if text.starts_with('\'') => Err(TomlError::at(
            line,
            "literal strings (single quotes) are not part of LunaLux's configuration format — \
             use double quotes.",
        )),
        _ if text.starts_with('[') || text.starts_with('{') => Err(TomlError::at(
            line,
            "arrays and inline tables are not part of LunaLux's configuration format.",
        )),
        _ => parse_integer(text, line),
    }
}

fn parse_string(text: &str, line: usize) -> Result<Value, TomlError> {
    if text.starts_with("\"\"\"") {
        return Err(TomlError::at(
            line,
            "multi-line strings are not part of LunaLux's configuration format.",
        ));
    }
    let mut chars = text.chars();
    chars.next(); // the opening quote
    let mut out = String::new();
    let mut closed = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                closed = true;
                break;
            }
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    return Err(TomlError::at(
                        line,
                        format!("`\\{other}` is not an escape LunaLux understands."),
                    ))
                }
                None => return Err(TomlError::at(line, "this text ends in a backslash.")),
            },
            other => out.push(other),
        }
    }
    if !closed {
        return Err(TomlError::at(line, "this text has no closing quote."));
    }
    if chars.next().is_some() {
        return Err(TomlError::at(
            line,
            "there is something after the closing quote.",
        ));
    }
    Ok(Value::String(out))
}

fn parse_integer(text: &str, line: usize) -> Result<Value, TomlError> {
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<i64>().map(Value::Integer).map_err(|_| {
        TomlError::at(
            line,
            format!("`{text}` is not a value LunaLux understands — expected text in quotes, a whole number, or true/false."),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# a leading comment
version = 1

[network]
interface = "en7"   # trailing comment

[device]
address = "10.1.2.3"
port = 8090
enabled = true
"#;

    #[test]
    fn reads_tables_scalars_and_comments() {
        let doc = Document::parse(SAMPLE).unwrap();
        assert_eq!(doc.get("", "version"), Some(&Value::Integer(1)));
        assert_eq!(
            doc.get("network", "interface"),
            Some(&Value::String("en7".into()))
        );
        assert_eq!(doc.get("device", "port"), Some(&Value::Integer(8090)));
        assert_eq!(doc.get("device", "enabled"), Some(&Value::Boolean(true)));
        assert_eq!(doc.get("device", "missing"), None);
    }

    #[test]
    fn lists_every_key_so_a_reader_can_report_unknown_ones() {
        let doc = Document::parse(SAMPLE).unwrap();
        assert_eq!(
            doc.keys(),
            vec![
                "version",
                "device.address",
                "device.enabled",
                "device.port",
                "network.interface",
            ]
        );
    }

    #[test]
    fn a_hash_inside_quotes_is_not_a_comment() {
        let doc = Document::parse(
            r#"[a]
b = "not # a comment""#,
        )
        .unwrap();
        assert_eq!(
            doc.get("a", "b"),
            Some(&Value::String("not # a comment".into()))
        );
    }

    #[test]
    fn escapes_round_trip_through_the_writer() {
        let mut writer = Writer::new();
        writer.table("paths").string("results", "a\"b\\c\td");
        let text = writer.finish();
        let doc = Document::parse(&text).unwrap();
        assert_eq!(
            doc.get("paths", "results"),
            Some(&Value::String("a\"b\\c\td".into()))
        );
    }

    #[test]
    fn refusals_name_the_line_and_say_what_is_accepted() {
        for (text, line, needle) in [
            ("[network\ninterface = \"en7\"", 1, "must end with `]`"),
            ("[network]\ninterface", 2, "expected `name = value`"),
            ("[network]\ninterface =", 2, "no value"),
            ("[network]\ngroups = [1, 2]", 2, "arrays and inline tables"),
            ("[network]\nname = 'en7'", 2, "literal strings"),
            ("[network]\nname = \"en7", 2, "no closing quote"),
            ("[network]\nname = \"a\\qb\"", 2, "not an escape"),
            (
                "[network]\nport = 12.5",
                2,
                "not a value LunaLux understands",
            ),
            ("a.b = 1", 1, "dotted key"),
            ("[[servers]]", 1, "arrays of tables"),
        ] {
            let error = Document::parse(text).unwrap_err();
            assert_eq!(error.line, line, "{text:?}");
            assert!(
                error.message.contains(needle),
                "{text:?} said {:?}, expected it to mention {needle:?}",
                error.message
            );
        }
    }

    #[test]
    fn underscores_in_numbers_are_read_the_way_toml_means_them() {
        let doc = Document::parse("[a]\nb = 1_000_000").unwrap();
        assert_eq!(doc.get("a", "b"), Some(&Value::Integer(1_000_000)));
    }
}
