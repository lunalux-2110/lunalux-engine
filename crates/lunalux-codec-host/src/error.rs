//! What can go wrong loading or driving a plugin.
//!
//! Every variant names the plugin, because a host with several loaded and
//! a message that says only "encode failed" has told an operator nothing
//! they can act on.

use std::path::PathBuf;

use thiserror::Error;

/// A failure loading a candidate plugin, or driving a loaded one.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    #[error("{path}: could not be opened as a dynamic library: {reason}")]
    Open { path: PathBuf, reason: String },
    #[error("{path}: exports no `lunalux_codec_describe_v1`, so it is not a LunaLux codec plugin")]
    NoDescribeSymbol { path: PathBuf },
    #[error("{path}: `lunalux_codec_describe_v1` returned null")]
    DescribeReturnedNull { path: PathBuf },
    #[error(
        "{path}: declares codec ABI version {found}, and this host speaks version {expected} — \
         skipped"
    )]
    AbiVersion {
        path: PathBuf,
        found: u32,
        expected: u32,
    },
    #[error("{path}: its `{field}` string is {reason}")]
    BadString {
        path: PathBuf,
        field: &'static str,
        reason: &'static str,
    },
    #[error(
        "{path}: declares {capability} but leaves `{entry_point}` null, so the host would be \
         calling through a null pointer to use it"
    )]
    MissingEntryPoint {
        path: PathBuf,
        capability: &'static str,
        entry_point: &'static str,
    },
    #[error(
        "{path}: declares neither encode nor decode, so there is nothing it could be asked to do"
    )]
    NoCapabilities { path: PathBuf },
    #[error(
        "{path}: accepts neither host planes nor a platform surface, so no frame could ever be \
         handed to it"
    )]
    NoFrameKind { path: PathBuf },
    #[error("the codec directory {path} could not be read: {reason}")]
    ReadDir { path: PathBuf, reason: String },

    // ---- driving a loaded plugin -------------------------------------
    #[error("codec `{codec}` cannot {what}")]
    Unsupported { codec: String, what: String },
    #[error("codec `{codec}` refused the {geometry} configuration: {reason}")]
    Configure {
        codec: String,
        geometry: String,
        reason: String,
    },
    #[error("codec `{codec}`: {call} failed ({detail}): {reason}")]
    Call {
        codec: String,
        call: &'static str,
        detail: &'static str,
        reason: String,
    },
    #[error(
        "codec `{codec}`: packet {index} needs more than the {capacity} bytes offered — the host \
         buffer is too small for this codec's packets"
    )]
    PacketBuffer {
        codec: String,
        index: u32,
        capacity: usize,
    },
    #[error(
        "codec `{codec}`: a frame needs at least one plane or a surface, and this one has neither"
    )]
    EmptyFrame { codec: String },
    #[error(
        "codec `{codec}`: a frame may carry at most {max} planes, and this one declares {found}"
    )]
    TooManyPlanes {
        codec: String,
        found: usize,
        max: usize,
    },
    #[error(
        "codec `{codec}`: handed a {found} frame, which it did not advertise — it accepts \
         {advertised}. A frame's chroma is what its bytes are, so this is a configuration to \
         fix, not a picture to convert"
    )]
    FrameChroma {
        codec: String,
        found: String,
        advertised: String,
    },
    #[error(
        "codec `{codec}`: a frame in a platform surface may carry at most {max} surfaces, and \
         this one needs {found}"
    )]
    TooManySurfaces {
        codec: String,
        found: usize,
        max: usize,
    },
}
