//! Parse errors (fatal, structural) and warnings (recoverable, content
//! level), both positioned by line number.

use thiserror::Error;

/// Structural problems that stop parsing outright: the input isn't SDP, or
/// is missing something RFC 8866 requires. Every variant carries the
/// 1-indexed line number the problem was found at (or the line count for
/// end-of-input problems).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SdpError {
    #[error("input is empty")]
    EmptyInput,
    #[error("line {line}: malformed line, expected \"<type>=<value>\"")]
    MalformedLine { line: usize },
    #[error("line {line}: expected '{expected}=' line, found '{found}='")]
    UnexpectedLineType {
        line: usize,
        expected: char,
        found: char,
    },
    #[error("line {line}: missing required '{kind}=' line")]
    MissingRequiredLine { line: usize, kind: char },
    #[error("line {line}: malformed '{kind}=' line: {reason}")]
    MalformedField {
        line: usize,
        kind: char,
        reason: String,
    },
    #[error("no 't=' (timing) line found before the first 'm=' line or end of input")]
    MissingTiming { line: usize },
    #[error("no 'm=' (media) sections found")]
    NoMediaSections,
}

/// Recoverable problems: parsing continues, but the caller should know
/// about these (Probe shows them to humans). Every variant carries the
/// 1-indexed line number.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SdpWarning {
    #[error("line {line}: unrecognized SDP line type '{kind}=', preserved verbatim")]
    UnknownLineType { line: usize, kind: char },
    #[error("line {line}: unrecognized attribute '{name}', preserved verbatim")]
    UnknownAttribute { line: usize, name: String },
    #[error("line {line}: unrecognized fmtp parameter '{key}', kept as a raw string")]
    UnrecognizedFmtpParam { line: usize, key: String },
    #[error(
        "line {line}: fmtp parameter '{key}' has an invalid value '{value}', kept as a raw string"
    )]
    InvalidFmtpParamValue {
        line: usize,
        key: String,
        value: String,
    },
    #[error(
        "line {line}: video fmtp could not be fully typed ({reason}), kept as a raw attribute"
    )]
    VideoFmtpFallback { line: usize, reason: String },
    #[error("line {line}: audio fmtp/rtpmap could not be fully typed ({reason}), kept as a raw attribute")]
    AudioFmtpFallback { line: usize, reason: String },
    #[error("line {line}: could not parse rtpmap value '{value}', kept as a raw attribute")]
    UnparsedRtpMap { line: usize, value: String },
    #[error("line {line}: could not parse ts-refclk value '{value}'")]
    UnparsedTsRefclk { line: usize, value: String },
    #[error("line {line}: could not parse mediaclk value '{value}'")]
    UnparsedMediaClk { line: usize, value: String },
    #[error("line {line}: could not parse source-filter value '{value}', kept as a raw attribute")]
    UnparsedSourceFilter { line: usize, value: String },
    #[error("line {line}: 'a=group' semantics '{semantics}' is not DUP, kept as a raw attribute")]
    UnsupportedGroupSemantics { line: usize, semantics: String },
}

/// The result of a successful parse: the typed description plus any
/// recoverable problems found along the way.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseOutcome {
    pub description: crate::model::StreamDescription,
    pub warnings: Vec<SdpWarning>,
}
