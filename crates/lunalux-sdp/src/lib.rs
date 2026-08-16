//! SDP parse/generate with the attributes ST 2110 and IPMX actually use.
//!
//! Turns SDP text into typed stream descriptions (and back). Tolerant of
//! real-device quirks: unknown attributes are preserved, problems become
//! warnings with positions, not crashes. Goal doc:
//! `../lunalux-meta/goals/lunalux-sdp.md`.
//!
//! [`parse`] is the entry point; [`StreamDescription::to_sdp_string`]
//! generates text back out. The typed model lives in [`model`], errors and
//! warnings in [`error`].

mod attrs;
mod fmtp;
mod generate;
mod parser;

pub mod error;
pub mod model;

pub use error::{ParseOutcome, SdpError, SdpWarning};
pub use model::StreamDescription;

/// Parses SDP text (RFC 8866, plus the ST 2110 / IPMX attributes this
/// crate understands) into a [`StreamDescription`]. See the crate docs for
/// the tolerance policy: structural problems are fatal
/// ([`SdpError`]), content problems are warnings ([`SdpWarning`]) and the
/// offending data is preserved.
pub fn parse(text: &str) -> Result<ParseOutcome, SdpError> {
    parser::parse(text)
}
