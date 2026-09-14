//! Typed SDP model: [`StreamDescription`] and its parts.
//!
//! This is the "typed twin of an SDP file" described in
//! `../lunalux-meta/interfaces/frame-model.md`. It is deliberately a plain
//! data model (no behavior beyond small formatting helpers) — [`crate::parse`]
//! builds it from text, [`StreamDescription::to_sdp_string`] turns it back
//! into text.

use std::fmt;

/// A parsed SDP session describing one ST 2110 stream (RFC 8866, plus the
/// ST 2110 / IPMX attributes this crate understands).
///
/// One SDP file conventionally describes one essence, but ST 2022-7
/// (`a=group:DUP`) links two `m=` sections as redundant legs of the same
/// essence, so `media` is a list rather than a single section.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamDescription {
    pub origin: Origin,
    pub session_name: String,
    /// `i=` at the session level, if present.
    pub session_info: Option<String>,
    /// `t=` lines. RFC 8866 requires at least one.
    pub timing: Vec<Timing>,
    /// Session-level `c=` line, if present (media sections may override it).
    pub connection: Option<ConnectionData>,
    /// `a=group:DUP` (ST 2022-7), if present.
    pub group_dup: Option<GroupDup>,
    /// Session-level attributes this crate doesn't model typed. Preserved
    /// verbatim so generation doesn't lose information.
    pub session_attributes: Vec<RawAttribute>,
    /// Other session-level lines (`i=`/`u=`/`e=`/`p=`/`b=`/`r=`/`z=`/`k=`)
    /// this crate doesn't model, preserved verbatim in original order.
    pub other_session_lines: Vec<RawLine>,
    pub media: Vec<MediaDescription>,
}

/// `o=<username> <sess-id> <sess-version> <nettype> <addrtype>
/// <unicast-address>`.
///
/// `sess-id`/`sess-version` are kept as strings (RFC 8866 allows values up
/// to 64 bits, and some real devices emit values wider than fit an
/// unsigned type this crate would otherwise pick); this crate never
/// interprets them numerically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub username: String,
    pub sess_id: String,
    pub sess_version: String,
    pub net_type: String,
    pub addr_type: AddrType,
    pub unicast_address: String,
}

/// `nettype` values this crate parses `addrtype` for. RFC 8866 defines a
/// registry; `IN` (Internet) is the only value ST 2110 uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrType {
    IP4,
    IP6,
}

impl fmt::Display for AddrType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AddrType::IP4 => "IP4",
            AddrType::IP6 => "IP6",
        })
    }
}

/// `t=<start-time> <stop-time>`. `0 0` conventionally means "permanent".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub start: u64,
    pub stop: u64,
}

/// `c=<nettype> <addrtype> <connection-address>`, with the optional
/// `/<ttl>` (IPv4 multicast) and `/<number of addresses>` suffixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionData {
    pub addr_type: AddrType,
    pub address: String,
    /// TTL suffix (`/<ttl>`), IPv4 multicast only.
    pub ttl: Option<u8>,
    /// Address-count suffix (`/<n>`), rarely used.
    pub num_addresses: Option<u32>,
}

/// `a=source-filter: <incl|excl> <nettype> <addrtype> <dest-addr>
/// <src-addr> ...` (RFC 4570) — the SSM source restriction for a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFilter {
    pub mode: FilterMode,
    pub net_type: String,
    pub addr_type: AddrType,
    pub dest_address: String,
    pub src_addresses: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode {
    Incl,
    Excl,
}

impl fmt::Display for FilterMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FilterMode::Incl => "incl",
            FilterMode::Excl => "excl",
        })
    }
}

/// `a=rtcp:<port> [<nettype> <addrtype> <address>]` (RFC 3605): the
/// transport address this media section's RTCP is sent to and received on.
///
/// ST 2110 senders conventionally leave it implicit — RTP on an even port,
/// RTCP on the next one up — and ADR 0010 decision 2 has LunaLux state it
/// explicitly rather than rely on that convention. The optional address
/// suffix is kept as the verbatim text after the port: this crate has no
/// use for a separate RTCP address, and preserving the tail round-trips a
/// device that sends one without pretending to interpret it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rtcp {
    pub port: u16,
    /// Everything after the port, if anything (e.g. `"IN IP4 10.0.0.7"`).
    pub address: Option<String>,
}

/// `a=group:DUP <mid> <mid>` (ST 2022-7 seamless redundancy): the listed
/// `mid`s (media section identifiers, `a=mid:`) carry duplicate essence.
/// Parsed, not honored — see the task brief's scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDup {
    pub mids: Vec<String>,
}

/// `a=ssrc:<ssrc-id> <attribute>[:<value>]` (RFC 5576): a property of one
/// RTP source within the media stream. Every Blackmagic transport file
/// carries one (`a=ssrc:… cname:…`), so it is typed here rather than left
/// to fall through as an "unrecognized attribute" warning an operator
/// learns to ignore. The attribute after the id is kept verbatim: this
/// crate has no use for a cname, and preserving the text round-trips a
/// device that sends one without pretending to interpret it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrcAttribute {
    /// The 32-bit synchronization source identifier.
    pub ssrc: u32,
    /// Everything after the id, if anything (e.g. `"cname:12B6…"`).
    pub attribute: Option<String>,
}

/// An attribute this crate doesn't parse into a typed field, kept verbatim
/// so round-tripping never silently drops information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAttribute {
    pub name: String,
    /// The text after `:`, if any (flag attributes like `a=recvonly` have
    /// no value).
    pub value: Option<String>,
}

/// A session- or media-level line this crate preserves but doesn't
/// interpret, keyed by its SDP type character (`i`, `u`, `e`, `p`, `b`,
/// `r`, `z`, `k`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawLine {
    pub kind: char,
    pub value: String,
}

/// `m=<media> <port>[/<port-count>] <proto> <fmt> ...`, plus the
/// attributes and connection data that apply to it.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaDescription {
    pub media_type: MediaType,
    pub port: u16,
    /// `/<port-count>` suffix, if present.
    pub port_count: Option<u16>,
    pub proto: String,
    /// Payload type numbers listed on the `m=` line.
    pub fmt: Vec<u8>,
    /// `i=` at the media level, if present.
    pub media_info: Option<String>,
    /// Media-level `c=`, if present (overrides the session-level one).
    pub connection: Option<ConnectionData>,
    pub source_filter: Option<SourceFilter>,
    /// `a=rtcp:` (RFC 3605), if present: where this stream's RTCP goes when
    /// it is not the default `port + 1`.
    pub rtcp: Option<Rtcp>,
    /// `a=mid:`, if present (referenced by `a=group:DUP` at session level).
    pub mid: Option<String>,
    pub rtpmap: Vec<RtpMap>,
    /// The payload type [`video_format`](Self::video_format) or
    /// [`audio_format`](Self::audio_format) describes, when either is
    /// `Some`. Used to regenerate the `a=fmtp:` line.
    pub payload_type: Option<u8>,
    pub video_format: Option<VideoFmtp>,
    pub audio_format: Option<AudioFmtp>,
    pub ts_refclk: Vec<TsRefClk>,
    pub mediaclk: Option<MediaClk>,
    /// `a=ssrc:` lines (RFC 5576), in original order. May repeat: the RFC
    /// allows one line per attribute per source.
    pub ssrc: Vec<SsrcAttribute>,
    pub direction: Option<Direction>,
    /// Attributes this crate doesn't parse into a typed field (including
    /// an `a=fmtp:` line this crate couldn't type — see
    /// [`payload_type`](Self::payload_type)'s doc), preserved verbatim.
    pub unknown_attributes: Vec<RawAttribute>,
    pub other_lines: Vec<RawLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaType {
    Video,
    Audio,
    Application,
    Other(String),
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaType::Video => f.write_str("video"),
            MediaType::Audio => f.write_str("audio"),
            MediaType::Application => f.write_str("application"),
            MediaType::Other(s) => f.write_str(s),
        }
    }
}

/// `sendrecv` / `sendonly` / `recvonly` / `inactive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Direction::SendRecv => "sendrecv",
            Direction::SendOnly => "sendonly",
            Direction::RecvOnly => "recvonly",
            Direction::Inactive => "inactive",
        })
    }
}

/// `a=rtpmap:<payload-type> <encoding-name>/<clock-rate>[/<params>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtpMap {
    pub payload_type: u8,
    pub encoding_name: String,
    pub clock_rate: u32,
    /// Third `/`-separated field, if present (audio channel count for
    /// L16/L24).
    pub encoding_params: Option<String>,
}

/// An exact rational rate (`<num>` or `<num>/<den>`), e.g. `60000/1001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

impl Rational {
    pub fn new(num: u32, den: u32) -> Self {
        Self { num, den }
    }
}

impl fmt::Display for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 {
            write!(f, "{}", self.num)
        } else {
            write!(f, "{}/{}", self.num, self.den)
        }
    }
}

/// ST 2110-20 `fmtp` sampling structure (fmtp param `sampling`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sampling {
    YCbCr422,
    YCbCr444,
    YCbCr420,
    Rgb,
    Other(String),
}

impl fmt::Display for Sampling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Sampling::YCbCr422 => "YCbCr-4:2:2",
            Sampling::YCbCr444 => "YCbCr-4:4:4",
            Sampling::YCbCr420 => "YCbCr-4:2:0",
            Sampling::Rgb => "RGB",
            Sampling::Other(s) => s,
        })
    }
}

/// fmtp param `colorimetry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Colorimetry {
    Bt601,
    Bt709,
    Bt2020,
    Bt2100,
    St2065_1,
    St2065_3,
    Other(String),
}

impl fmt::Display for Colorimetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Colorimetry::Bt601 => "BT601",
            Colorimetry::Bt709 => "BT709",
            Colorimetry::Bt2020 => "BT2020",
            Colorimetry::Bt2100 => "BT2100",
            Colorimetry::St2065_1 => "ST2065-1",
            Colorimetry::St2065_3 => "ST2065-3",
            Colorimetry::Other(s) => s,
        })
    }
}

/// fmtp param `PM` (packing mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackingMode {
    General,
    Block,
    Other(String),
}

impl fmt::Display for PackingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PackingMode::General => "2110GPM",
            PackingMode::Block => "2110BPM",
            PackingMode::Other(s) => s,
        })
    }
}

/// fmtp param `TP` (ST 2110-21 timestamp/traffic-shaping class).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TpMode {
    Narrow,
    NarrowLinear,
    Wide,
    Other(String),
}

impl fmt::Display for TpMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TpMode::Narrow => "2110TPN",
            TpMode::NarrowLinear => "2110TPNL",
            TpMode::Wide => "2110TPW",
            TpMode::Other(s) => s,
        })
    }
}

/// What an `m=video` section's `a=rtpmap` encoding name says the essence
/// is: uncompressed, or one of the compressed essences ST 2110-22 carries.
///
/// ADR 0026 decision 1 — **the -22 framing is ours and codec-agnostic** —
/// is why this is a table and not a special case. LunaLux can receive,
/// identify and measure any conformant compressed stream; only turning its
/// bits into pixels needs a plugin. So the parse side's job is to *name*
/// the essence, and nothing here has any opinion about whether a codec for
/// it is installed.
///
/// [`VideoEncoding::Other`] is not a failure. A `video/h264` description
/// parses, round-trips and reports its encoding honestly; what this engine
/// will not do with it is claim it can show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEncoding {
    /// `raw` — ST 2110-20 uncompressed, the engine's own default.
    Raw,
    /// An ST 2110-22 compressed essence this crate knows by name.
    Compressed(CompressedVideo),
    /// An encoding name with no table entry here, kept verbatim.
    Other(String),
}

/// The compressed video essences this crate has a table entry for.
///
/// **Adding one is a row, not a rewrite** — which is the shape ADR 0026
/// decision 3 asks for. JPEG XS (`jxsv`, RFC 9134) is the row that would
/// come next if interop ever demanded it, and it would cost this enum one
/// variant, [`COMPRESSED_VIDEO_ENCODINGS`] one line, and nothing else:
/// the payload framing, the session code and the pacer are all
/// codec-agnostic already. **LunaLux would still ship no encoder for it**
/// — the Vectis patent pool against ADR 0003 is settled in C-01's notes
/// and is not re-litigated here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressedVideo {
    /// `video/pyrowave` — ADR 0026 decision 3's **private mapping**, said
    /// plainly: LunaLux-to-LunaLux only, like MAXUDP jumbo, and never on a
    /// converter path. Exactly right for generator→multiviewer and
    /// machine-to-machine monitoring, which is what it is for.
    Pyrowave,
}

/// The table. One row per compressed essence this crate can name.
pub const COMPRESSED_VIDEO_ENCODINGS: &[(&str, CompressedVideo)] =
    &[("pyrowave", CompressedVideo::Pyrowave)];

impl CompressedVideo {
    /// The SDP media subtype, without the `video/`.
    pub fn subtype(self) -> &'static str {
        COMPRESSED_VIDEO_ENCODINGS
            .iter()
            .find(|(_, v)| *v == self)
            .map(|(name, _)| *name)
            // The table is exhaustive over this enum by construction, and
            // a test asserts it; the fallback exists so that adding a
            // variant and forgetting the row is a wrong *name*, not a
            // panic in a library.
            .unwrap_or("unknown")
    }

    /// Whether this essence is LunaLux-only rather than something a third
    /// party's device could be expected to receive.
    ///
    /// ADR 0026 decision 3 requires this to be said rather than implied,
    /// and a typed answer is how an operator-facing tool says it without
    /// re-deriving the reasoning.
    pub fn is_private_mapping(self) -> bool {
        match self {
            CompressedVideo::Pyrowave => true,
        }
    }
}

impl fmt::Display for CompressedVideo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.subtype())
    }
}

impl VideoEncoding {
    /// Reads an `a=rtpmap` encoding name. Matched case-insensitively,
    /// because SDP's tokens are.
    pub fn from_encoding_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("raw") {
            return VideoEncoding::Raw;
        }
        for (subtype, essence) in COMPRESSED_VIDEO_ENCODINGS {
            if name.eq_ignore_ascii_case(subtype) {
                return VideoEncoding::Compressed(*essence);
            }
        }
        VideoEncoding::Other(name.to_string())
    }

    /// The encoding name this belongs on an `a=rtpmap` line as.
    pub fn encoding_name(&self) -> &str {
        match self {
            VideoEncoding::Raw => "raw",
            VideoEncoding::Compressed(essence) => essence.subtype(),
            VideoEncoding::Other(name) => name,
        }
    }

    /// The compressed essence this is, if it is one.
    pub fn compressed(&self) -> Option<CompressedVideo> {
        match self {
            VideoEncoding::Compressed(essence) => Some(*essence),
            _ => None,
        }
    }

    /// Whether this essence needs a codec plugin before it can become
    /// pixels. Framing is not the codec (ADR 0015 §1): everything else
    /// about such a stream works without one.
    pub fn needs_codec(&self) -> bool {
        !matches!(self, VideoEncoding::Raw)
    }
}

impl fmt::Display for VideoEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.encoding_name())
    }
}

/// Typed ST 2110-20 video `fmtp` parameters.
///
/// `sampling`, `depth`, `width`, `height`, and `exactframerate` are the
/// fields required for this struct to exist at all (per the task brief);
/// everything else is optional. Any `fmtp` parameter this crate doesn't
/// know about is kept in `unrecognized` verbatim, with a parse warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFmtp {
    /// What `a=rtpmap`'s encoding name says this essence is: `raw` for
    /// ST 2110-20, or a compressed essence carried per ST 2110-22.
    ///
    /// It comes from the `a=rtpmap` line rather than from `a=fmtp`, the
    /// same way [`AudioFmtp::encoding`] does — the fmtp parameters
    /// describe the *picture* (size, rate, sampling, depth), and every one
    /// of them means the same thing whether the bits are compressed or
    /// not, which is exactly why the -22 framing could be codec-agnostic
    /// in the first place.
    pub encoding: VideoEncoding,
    pub sampling: Sampling,
    pub depth: u8,
    pub width: u32,
    pub height: u32,
    pub exactframerate: Rational,
    pub colorimetry: Option<Colorimetry>,
    pub packing_mode: Option<PackingMode>,
    /// `SSN`: the SMPTE standard number string, e.g. `"ST2110-20:2017"`.
    pub smpte_standard_number: Option<String>,
    pub tp_mode: Option<TpMode>,
    pub troff: Option<u32>,
    pub cmax: Option<u32>,
    /// `MAXUDP`: the largest UDP payload — RTP header included — this
    /// stream's datagrams carry.
    ///
    /// Absent means the reader learns nothing and should assume the
    /// standard-MTU case; ST 2110-20 names 1460 as the conventional value
    /// and 8960 as the jumbo one, but the parameter is a byte count and
    /// this crate keeps whatever was written. It is the one `fmtp`
    /// parameter a receiver needs *before* the first packet arrives, since
    /// it is what a receive buffer has to be sized against: too small and
    /// every datagram is truncated.
    pub max_udp: Option<u32>,
    /// `interlace` flag param (present/absent).
    pub interlace: bool,
    /// `segmented` flag param (present/absent; only meaningful with
    /// `interlace`, per ST 2110-20 — this crate doesn't enforce that).
    pub segmented: bool,
    /// Unrecognized `key=value` (or bare flag) params, in original order.
    pub unrecognized: Vec<(String, String)>,
}

/// fmtp param `encoding-name` from `a=rtpmap` (ST 2110-30 audio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEncoding {
    L16,
    L24,
    Other(String),
}

impl fmt::Display for AudioEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AudioEncoding::L16 => "L16",
            AudioEncoding::L24 => "L24",
            AudioEncoding::Other(s) => s,
        })
    }
}

/// Typed ST 2110-30 audio format (parse-only per the task brief: fields are
/// captured, not validated or acted on).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFmtp {
    /// From `a=rtpmap`'s encoding name.
    pub encoding: AudioEncoding,
    /// From `a=rtpmap`'s clock rate.
    pub sample_rate: u32,
    /// From `a=rtpmap`'s encoding params (channel count); defaults to 1
    /// per RFC 3551 when absent.
    pub channels: u16,
    /// From `a=ptime`, milliseconds.
    pub ptime_ms: Option<f64>,
    /// Raw `a=fmtp` params (e.g. `channel-order`), parse-only.
    pub fmtp_params: Vec<(String, String)>,
}

/// `a=ts-refclk` (RFC 7273): the reference clock a sender/receiver locks
/// timestamps to. Media-level, may repeat (redundant clock references).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsRefClk {
    pub source: TsRefClkSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TsRefClkSource {
    /// `ptp=<version>:<grandmaster-id>[:<domain>]`, e.g.
    /// `ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:24`.
    Ptp {
        version: String,
        grandmaster: String,
        domain: Option<u8>,
    },
    /// `ptp=traceable`: locked to PTP without identifying a grandmaster.
    PtpTraceable,
    /// `localmac=<mac-address>`.
    LocalMac {
        mac: String,
    },
    Other(String),
}

/// `a=mediaclk` (draft-ietf-mmusic-mediaclk / used by ST 2110): how the RTP
/// media clock relates to the reference clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaClk {
    pub kind: MediaClkKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaClkKind {
    /// `direct=<offset>`: RTP timestamps are directly derived from the
    /// reference clock, `offset` ticks from clock epoch.
    Direct {
        offset: u32,
    },
    Other(String),
}
