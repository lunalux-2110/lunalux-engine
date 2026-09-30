//! What can go wrong configuring or starting a session.
//!
//! Two levels, because they have two different audiences.
//! [`ConfigError`] is what a *human* did (or what a device declared): an SDP
//! this engine cannot receive, named down to the offending field, per
//! frame-model.md's "a receiver declines clearly, it doesn't guess".
//! [`StreamError`] wraps that plus everything the machine can refuse — a
//! socket that won't bind, a thread that won't spawn.

use std::io;

use lunalux_net::NetError;
use st2110_core::audio::AudioError;
use st2110_core::scanline::ScanlineError;
use thiserror::Error;

/// A stream description this engine cannot turn into a receiver session.
///
/// Every variant names the SDP field responsible, so the message tells an
/// operator what to change on the sender rather than what broke inside us.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("SDP describes no media sections (no m= line)")]
    NoMediaSection,
    #[error(
        "SDP media section {index} is `m={media_type}`, not video (2110-30 audio is \
         AudioReceiverConfig's business, not this one's)"
    )]
    NotVideo { index: usize, media_type: String },
    #[error(
        "SDP media section {index} has no typed ST 2110-20 format: its a=fmtp line is missing or \
         could not be parsed (sampling, depth, width, height and exactframerate are all required)"
    )]
    MissingVideoFormat { index: usize },
    #[error(
        "SDP field `sampling={value}` is not receivable: this engine implements YCbCr-4:2:2 only"
    )]
    UnsupportedSampling { value: String },
    #[error("SDP field `depth={value}` is not receivable: this engine implements 10-bit only")]
    UnsupportedDepth { value: u8 },
    /// The mirror of [`ConfigError::NotCompressed`], and the more
    /// dangerous direction of the two.
    ///
    /// A compressed essence's `a=fmtp` line carries the same sampling,
    /// depth, width and height a raw one does — that is exactly why ADR
    /// 0026's framing could be codec-agnostic — so nothing in those
    /// fields distinguishes a bitstream from pgroups. Without this
    /// variant a `video/pyrowave` 4:2:2 stream mapped to a perfectly
    /// valid-looking uncompressed configuration and its payloads were
    /// depacketized as ST 2110-20 SRD: coded bytes placed as if they were
    /// pixels, and the resulting nonsense counted as damage, with nothing
    /// anywhere saying the essence had never been raw (T-02's measured
    /// table).
    ///
    /// So the encoding is read before the sampling is, and the refusal
    /// names the encoding rather than blaming a field that is not at
    /// fault.
    #[error(
        "SDP `a=rtpmap` declares `video/{encoding}`, a compressed essence: this is the \
         ST 2110-20 uncompressed receive path, which would depacketize the bitstream as \
         pixels. Decoding it needs a codec plugin — see `--codec-dir`"
    )]
    NeedsCodec { encoding: String },
    #[error(
        "SDP field `interlace` is set: interlaced and segmented transport is not receivable yet — \
         field-2 row numbering is unverified against real hardware (st2110-core open question)"
    )]
    UnsupportedInterlace,
    #[error("SDP fields `width={width};height={height}` are not a receivable geometry: {source}")]
    UnsupportedGeometry {
        width: u32,
        height: u32,
        #[source]
        source: ScanlineError,
    },
    #[error(
        "SDP field `a=rtpmap:{payload_type}` declares clock rate {clock_rate} Hz; ST 2110-20 video \
         is always 90000 Hz"
    )]
    UnsupportedClockRate { payload_type: u8, clock_rate: u32 },
    /// ADR 0026's compressed path declining an uncompressed stream. Not a
    /// complaint about the description — `raw` is a perfectly good essence
    /// — but a statement that `ReceiverConfig` is the session for it.
    #[error(
        "SDP media section {index} declares `{encoding}`, which is not a compressed essence: an ST 2110-20 stream is ReceiverConfig's business, not the -22 path's"
    )]
    NotCompressed { index: usize, encoding: String },
    #[error("SDP has no connection address for media section {index} (no c= line at media or session level)")]
    MissingConnection { index: usize },
    #[error("SDP connection address `{address}` is not an IPv4 address: {reason}")]
    InvalidConnectionAddress { address: String, reason: String },
    #[error("SDP `a=source-filter` address `{address}` is not an IPv4 address: {reason}")]
    InvalidSourceAddress { address: String, reason: String },
    #[error(
        "SDP `a=source-filter:excl` excludes sources; this engine can only honour an inclusive \
         (source-specific) filter"
    )]
    ExclusiveSourceFilter,
    #[error("SDP media section {index} declares port 0 (an inactive stream)")]
    InactivePort { index: usize },
    /// ADR 0035 decision 5's receiver half: a stream declaring a bigger
    /// datagram than this machine advertises over NMOS
    /// (`urn:x-lunalux:cap:transport:max_udp`). Named down to both numbers,
    /// the way the standard's own wording suggests: a large-packet route
    /// with nothing arriving is diagnosed from the switch, not the engine
    /// (ADR 0035 decision 7), but a mismatch caught here never gets that
    /// far — nothing is joined.
    #[error(
        "SDP declares `MAXUDP={declared}`; this machine's receiver takes at most {cap} octets — \
         check that the switch passes jumbo frames, or send at standard size"
    )]
    MaxUdpAboveCap { declared: u32, cap: u32 },

    // --- audio, 2110-30 (M5-01a) --------------------------------------
    // The same statement as the video variants above, about the handful
    // of fields a 2110-30 description actually carries. There are fewer
    // of them because there is less to decline: an audio essence is
    // described almost entirely by `a=rtpmap` and `a=ptime`.
    #[error(
        "SDP media section {index} is `m={media_type}`, not audio (2110-20 video is \
         ReceiverConfig's business, not this one's)"
    )]
    NotAudio { index: usize, media_type: String },
    #[error(
        "SDP media section {index} has no typed ST 2110-30 format: without an a=rtpmap line \
         there is nothing to say what the samples are (depth, rate and channel count all come \
         from it)"
    )]
    MissingAudioFormat { index: usize },
    #[error(
        "SDP `a=rtpmap` encoding `{value}` is not receivable: this engine implements L16 and L24"
    )]
    UnsupportedEncoding { value: String },
    #[error("SDP audio format is not receivable: {source}")]
    UnsupportedAudioFormat {
        #[source]
        source: AudioError,
    },

    // --- sender-side (M4-02) ------------------------------------------
    // A sender's configuration is the primary fact rather than something
    // a device declared, so these name the field of `SenderConfig` at
    // fault. They are the same kind of statement as the ones above: what
    // to change, not what broke inside us.
    #[error("frame rate {num}/{den} is not a rate: both parts must be non-zero")]
    InvalidFrameRate { num: u32, den: u32 },
    #[error(
        "scan mode `{scan}` cannot be sent: this engine packetizes progressive frames only — \
         field-2 row numbering is unverified against real hardware, exactly as the receive side \
         declines it (st2110-core open question)"
    )]
    UnsupportedScanForSender { scan: String },
    #[error("payload budget {budget} bytes cannot carry this geometry: {source}")]
    UnsupportedPayloadBudget {
        budget: usize,
        #[source]
        source: ScanlineError,
    },
    #[error(
        "payload budget {budget} bytes plus a 12-byte RTP header does not fit a {buffer}-byte \
         packet buffer"
    )]
    PayloadBudgetExceedsBuffer { budget: usize, buffer: usize },
    #[error("invalid sender frame pool: {reason}")]
    InvalidSendPool { reason: &'static str },
    #[error("audio essence is not sendable: {source}")]
    UnsendableAudio {
        #[source]
        source: AudioError,
    },
    #[error(
        "audio packet of {payload} bytes plus a 12-byte RTP header does not fit a {buffer}-byte \
         packet buffer: raise the packet buffer size or lower the packet time"
    )]
    AudioPacketExceedsBuffer { payload: usize, buffer: usize },
}

/// Anything that can stop a session from existing or running.
#[derive(Debug, Error)]
pub enum StreamError {
    #[error("stream description cannot be received: {0}")]
    Config(#[from] ConfigError),
    #[error("network: {0}")]
    Net(#[from] NetError),
    #[error("frame geometry: {0}")]
    Geometry(#[from] ScanlineError),
    #[error("invalid frame pool: {reason}")]
    InvalidFramePool { reason: &'static str },
    #[error("invalid frame queue capacity: {reason}")]
    InvalidFrameQueue { reason: &'static str },
    #[error("audio format: {0}")]
    Audio(#[from] AudioError),
    #[error(
        "no receiver configurations and no headroom: a shared RX thread with no flows and no \
         room to gain any would receive nothing, ever"
    )]
    NoReceivers,
    /// A patch named an RX group this engine does not have (MV-03) —
    /// almost always a group from an engine that has since been shut down.
    #[error("this engine has no such RX group; it may belong to an engine that was shut down")]
    NoSuchRxGroup,
    /// A flow wanted packet buffers larger than the shared RX thread's
    /// pool holds (MV-05).
    ///
    /// Refused rather than accepted, because the alternative is silent:
    /// the thread's pool was sized once when the group was opened, a
    /// buffer cannot be grown while the RX thread is reading it, and a
    /// stream whose datagrams do not fit would be *truncated* — which
    /// arrives as a damaged picture with no line anywhere saying the
    /// buffer was the reason.
    #[error(
        "this stream wants {wanted}-byte packet buffers and the shared RX thread's pool holds          {available}: a pool is sized when its group is opened and cannot grow under the RX          thread, so open the group with buffers this large or give this stream a session of          its own"
    )]
    PacketBufferTooSmallForGroup { wanted: usize, available: usize },
    #[error(
        "sender configuration emits no essence: `send_video` is false and no audio essence is \
         configured, so there would be nothing to open a socket for"
    )]
    NoEssences,
    #[error("spawning session thread: {source}")]
    SpawnSessionThread {
        #[source]
        source: io::Error,
    },
    /// ADR 0025's surface storage refused to be made or mapped. The one
    /// fallible step in a surface-backed frame's life, and it happens
    /// before the frame exists rather than somewhere in the middle of a
    /// session.
    /// A codec plugin refused something. ADR 0015's boundary reporting
    /// through: the codec's own words reach the operator rather than
    /// being flattened into "encode failed".
    #[error("codec: {source}")]
    Codec {
        #[source]
        source: lunalux_codec_host::CodecError,
    },
    /// A receiver asked for GPU-resident frames ([`crate::ConsumerFrames::Gpu`])
    /// and this machine or this codec cannot give them (LX-09). Refused
    /// when the session starts, never mid-stream.
    #[error("GPU-resident frames: {reason}")]
    GpuFrames { reason: String },
    #[cfg(target_os = "macos")]
    #[error("a {bytes}-byte GPU-shareable frame buffer: {source}")]
    MapSurface {
        bytes: usize,
        #[source]
        source: lunalux_surface::SurfaceError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole point of these variants is the message an operator reads,
    /// so the wording is the thing worth asserting.
    #[test]
    fn config_errors_name_the_sdp_field_at_fault() {
        let err = ConfigError::UnsupportedSampling {
            value: "RGB".to_string(),
        };
        assert!(err.to_string().contains("sampling=RGB"), "{err}");

        let err = ConfigError::UnsupportedDepth { value: 8 };
        assert!(err.to_string().contains("depth=8"), "{err}");

        let err = ConfigError::UnsupportedGeometry {
            width: 1921,
            height: 1080,
            source: ScanlineError::InvalidWidth { width: 1921 },
        };
        let text = err.to_string();
        assert!(text.contains("width=1921"), "{text}");
        assert!(text.contains("height=1080"), "{text}");
    }

    #[test]
    fn stream_error_keeps_the_config_error_readable() {
        let err = StreamError::from(ConfigError::UnsupportedInterlace);
        assert!(err.to_string().contains("interlace"), "{err}");
    }
}
