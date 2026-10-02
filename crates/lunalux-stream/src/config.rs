//! Turning a `StreamDescription` into a receiver session's configuration —
//! including the `VideoFmtp` → `VideoFormat` mapping frame-model.md's
//! ratified split puts in this crate.
//!
//! The rule that shapes this module: **a receiver declines clearly, it does
//! not guess.** Anything about a declared stream that this engine cannot
//! honour comes back as a [`ConfigError`] naming the SDP field responsible,
//! before a socket is opened or a thread is spawned. What it *can* honour it
//! turns into plain, inspectable numbers: an address to join, a geometry, a
//! format, and the sizes of the four bounded resources a session owns.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;

use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::{
    ConnectionData, FilterMode, MediaDescription, MediaType, Rational, Sampling, StreamDescription,
    VideoFmtp,
};
use st2110_core::format::{Colorimetry, PixelFormat, ScanMode, VideoFormat};

use crate::error::ConfigError;

/// Default receive buffer size per packet. 1500 bytes is the standard MTU
/// every ST 2110 sender this project has met stays inside; a stream using
/// jumbo frames needs this raised, and will otherwise show up as
/// `truncated` in the RX counters rather than silently corrupt.
///
/// A description that declares `MAXUDP` raises it on its own —
/// see [`ReceiverConfig::from_media`].
pub const DEFAULT_PACKET_BUFFER_BYTES: usize = 1500;

/// The largest per-packet receive buffer a *declaration* may ask for.
///
/// `MAXUDP` arrives from outside, and the pool built from it is
/// [`DEFAULT_PACKET_POOL_BUFFERS`] buffers deep — so a file claiming
/// 65535-byte datagrams would have this engine allocate half a gigabyte
/// before deciding whether it liked the stream. 9216 is the largest jumbo
/// frame any Ethernet interface this project runs on will carry, which
/// makes anything above it a claim no wire could honour anyway.
pub const MAX_DECLARED_PACKET_BUFFER_BYTES: usize = 9216;

/// Default packet pool size: ~30 ms of a 1080p59.94 flow (~270k packets/s),
/// the sizing packet-model.md rule 1 asks for.
pub const DEFAULT_PACKET_POOL_BUFFERS: usize = 8192;

/// The floor under the *scaled* receive pool ([`scaled_packet_pool_buffers`]),
/// so a very large `MAXUDP` cannot scale it down to nothing — mirrors
/// `lunalux-pattern`'s `MIN_TX_PACKETS` on the sender side (TR-05).
pub(crate) const MIN_PACKET_POOL_BUFFERS: usize = 256;

/// ST 2110-10 §6.3's Standard UDP Size Limit: the largest datagram every
/// receiver must take, UDP header included. A description that says
/// nothing about `MAXUDP` is exactly this (§8.6), and it is also the
/// default a machine that has said nothing itself advertises (ADR 0035
/// decision 4).
pub(crate) const STANDARD_UDP_SIZE_LIMIT: u32 = 1460;

/// The UDP header's own octets — not the RTP header's, and not the
/// payload's. ADR 0035 decision 3: `MAXUDP` means the *datagram's* size,
/// so this is added on top of the RTP header and the payload budget, and
/// it is also the safety margin [`declared_packet_buffer_bytes`] adds for
/// an older LunaLux sender that left it out (TR-07 measured our own SDP 8
/// short of what the standard means).
pub(crate) const UDP_HEADER_LEN: usize = 8;

/// Default RX → session queue depth.
pub const DEFAULT_PACKET_QUEUE_CAPACITY: usize = 4096;

/// Default frame pool: one frame being filled, [`DEFAULT_FRAME_QUEUE_CAPACITY`]
/// queued, one in the consumer's hands, one of slack.
pub const DEFAULT_FRAME_POOL_FRAMES: usize = 6;

/// Default delivery queue depth: enough that a consumer hiccup of a couple of
/// frame periods costs nothing, small enough that a consumer which falls
/// behind for real shows the *current* picture rather than a stale backlog.
pub const DEFAULT_FRAME_QUEUE_CAPACITY: usize = 3;

/// Everything a receiver session needs to know, with nothing left to
/// interpret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverConfig {
    /// A name for logs and diagnostics (the SDP session name, by default).
    pub name: String,
    /// Multicast group (or local unicast address) and port to receive on.
    pub bind: SocketAddrV4,
    /// Which interface to join the group on.
    pub interface: InterfaceSelector,
    /// Sources for a source-specific join, from `a=source-filter`. Empty
    /// means any-source.
    pub sources: Vec<Ipv4Addr>,
    /// The RTP payload type this session accepts; packets carrying anything
    /// else are counted and dropped. `None` accepts every payload type,
    /// which is what an SDP without `a=rtpmap` leaves us.
    pub payload_type: Option<u8>,
    /// What the pixels are.
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    /// Declared frame rate (`exactframerate`). Carried for reporting; the
    /// receive path never assumes it, since the wire's timestamps are the
    /// authority.
    pub frame_rate: Rational,
    /// Frame buffers to allocate up front.
    pub frame_pool_frames: usize,
    /// Frames the delivery queue holds before it starts evicting the oldest.
    pub frame_queue_capacity: usize,
    /// Packet buffers to allocate up front (live path only).
    pub packet_pool_buffers: usize,
    /// Bytes per packet buffer (live path only).
    pub packet_buffer_bytes: usize,
    /// RX → session queue depth (live path only).
    pub packet_queue_capacity: usize,
    /// The sender's own `MAXUDP`, exactly as declared — before
    /// [`declared_packet_buffer_bytes`]'s `+8` margin and ceiling are
    /// applied to [`ReceiverConfig::packet_buffer_bytes`]. `None` when the
    /// description said nothing, which ST 2110-10 §8.6 makes the standard
    /// 1460. Kept so [`ReceiverConfig::declined_for_cap`] can compare what
    /// the sender actually claimed against this machine's own advertised
    /// limit, without re-parsing the SDP (ADR 0035 decision 5's receiver
    /// half).
    pub declared_max_udp: Option<u32>,
}

impl ReceiverConfig {
    /// Whether a receiver configured as `other` can be fed by the session
    /// reassembling for this one (MV-29): the same packets, on the same
    /// socket, turned into the same picture. The name and the frame pool
    /// and queue sizes are each receiver's own and may differ; the packet
    /// buffers and queue are the session's, which is the first receiver's.
    pub(crate) fn shares_reassembly_with(&self, other: &ReceiverConfig) -> bool {
        self.bind == other.bind
            && self.interface == other.interface
            && self.sources == other.sources
            && self.payload_type == other.payload_type
            && self.format == other.format
            && self.width == other.width
            && self.height == other.height
            && self.frame_rate == other.frame_rate
    }

    /// Configure a receiver from a parsed SDP.
    ///
    /// Uses the first video media section. When `a=group:DUP` links two
    /// ST 2022-7 legs, that means the *first* leg only: seamless merging is
    /// out of scope here (a receiver on one leg of a redundant pair is
    /// correct behaviour, just not protected).
    pub fn from_stream_description(sdp: &StreamDescription) -> Result<Self, ConfigError> {
        if sdp.media.is_empty() {
            return Err(ConfigError::NoMediaSection);
        }
        let (index, media) = sdp
            .media
            .iter()
            .enumerate()
            .find(|(_, m)| m.media_type == MediaType::Video)
            .ok_or_else(|| ConfigError::NotVideo {
                index: 0,
                media_type: sdp.media[0].media_type.to_string(),
            })?;

        let mut config = Self::from_media(index, media, sdp.connection.as_ref())?;
        if !sdp.session_name.is_empty() && sdp.session_name != " " {
            config.name = sdp.session_name.clone();
        }
        Ok(config)
    }

    /// Configure a receiver from one media section, falling back to the
    /// session-level `c=` line for its address.
    pub fn from_media(
        index: usize,
        media: &MediaDescription,
        session_connection: Option<&ConnectionData>,
    ) -> Result<Self, ConfigError> {
        if media.media_type != MediaType::Video {
            return Err(ConfigError::NotVideo {
                index,
                media_type: media.media_type.to_string(),
            });
        }
        if media.port == 0 {
            return Err(ConfigError::InactivePort { index });
        }
        let fmtp = media
            .video_format
            .as_ref()
            .ok_or(ConfigError::MissingVideoFormat { index })?;

        let format = video_format_from_fmtp(fmtp)?;
        format
            .frame_bytes(fmtp.width, fmtp.height)
            .map_err(|source| ConfigError::UnsupportedGeometry {
                width: fmtp.width,
                height: fmtp.height,
                source,
            })?;

        // ST 2110-20 video is 90 kHz, always. A declaration that says
        // otherwise is a stream we would mis-time, so decline it.
        let payload_type = media
            .payload_type
            .or(media.rtpmap.first().map(|r| r.payload_type));
        if let Some(rtpmap) = media
            .rtpmap
            .iter()
            .find(|r| Some(r.payload_type) == payload_type)
        {
            if rtpmap.clock_rate != st2110_core::VIDEO_RTP_CLOCK_HZ {
                return Err(ConfigError::UnsupportedClockRate {
                    payload_type: rtpmap.payload_type,
                    clock_rate: rtpmap.clock_rate,
                });
            }
        }

        let connection = media
            .connection
            .as_ref()
            .or(session_connection)
            .ok_or(ConfigError::MissingConnection { index })?;
        let address = Ipv4Addr::from_str(&connection.address).map_err(|e| {
            ConfigError::InvalidConnectionAddress {
                address: connection.address.clone(),
                reason: e.to_string(),
            }
        })?;

        let mut sources = Vec::new();
        if let Some(filter) = &media.source_filter {
            if filter.mode != FilterMode::Incl {
                return Err(ConfigError::ExclusiveSourceFilter);
            }
            for src in &filter.src_addresses {
                // `*` is RFC 4570's "any source", i.e. no filter at all.
                if src == "*" {
                    continue;
                }
                sources.push(Ipv4Addr::from_str(src).map_err(|e| {
                    ConfigError::InvalidSourceAddress {
                        address: src.clone(),
                        reason: e.to_string(),
                    }
                })?);
            }
        }

        let packet_buffer_bytes = declared_packet_buffer_bytes(fmtp.max_udp);
        Ok(Self {
            name: format!("{}:{}", address, media.port),
            bind: SocketAddrV4::new(address, media.port),
            interface: InterfaceSelector::Default,
            sources,
            payload_type,
            format,
            width: fmtp.width,
            height: fmtp.height,
            frame_rate: fmtp.exactframerate,
            frame_pool_frames: DEFAULT_FRAME_POOL_FRAMES,
            frame_queue_capacity: DEFAULT_FRAME_QUEUE_CAPACITY,
            packet_pool_buffers: scaled_packet_pool_buffers(packet_buffer_bytes),
            packet_buffer_bytes,
            packet_queue_capacity: DEFAULT_PACKET_QUEUE_CAPACITY,
            declared_max_udp: fmtp.max_udp,
        })
    }

    /// Bytes in one frame of this configuration's format and geometry.
    /// Cannot fail: the geometry was validated when the config was built.
    pub fn frame_bytes(&self) -> usize {
        self.format
            .frame_bytes(self.width, self.height)
            .unwrap_or_default()
    }

    /// Join on a specific interface. Naming one is effectively mandatory on
    /// a multi-homed host.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Override the name used in diagnostics.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Size the frame pool and the delivery queue. The pool must exceed the
    /// queue: something has to be left to fill while the queue is full.
    pub fn with_frame_buffers(mut self, frames: usize, queue_capacity: usize) -> Self {
        self.frame_pool_frames = frames;
        self.frame_queue_capacity = queue_capacity;
        self
    }

    /// Size the packet pool and queue (live receive path only).
    pub fn with_packet_buffers(
        mut self,
        buffers: usize,
        buffer_bytes: usize,
        queue_capacity: usize,
    ) -> Self {
        self.packet_pool_buffers = buffers;
        self.packet_buffer_bytes = buffer_bytes;
        self.packet_queue_capacity = queue_capacity;
        self
    }

    /// Accept only this RTP payload type.
    pub fn with_payload_type(mut self, payload_type: Option<u8>) -> Self {
        self.payload_type = payload_type;
        self
    }

    /// Refuse this description if its sender declares a bigger datagram
    /// than `cap` — this machine's own advertised limit over NMOS
    /// (`urn:x-lunalux:cap:transport:max_udp`), `None` meaning the
    /// standard default (ADR 0035 decision 5's receiver half).
    ///
    /// A sender that declared nothing is the standard's own 1460 (§8.6),
    /// so it is never refused by a machine that has said nothing either —
    /// the same "a device that says nothing takes 1460" rule applied to
    /// both ends of the comparison. Call this before opening a socket or
    /// joining a group; on `Err`, nothing should be.
    pub fn declined_for_cap(&self, cap: Option<u32>) -> Result<(), ConfigError> {
        declined_for_cap(self.declared_max_udp, cap)
    }
}

/// [`ReceiverConfig::declined_for_cap`] for any receiver that kept its
/// sender's `MAXUDP` — the compressed one too (TR-10).
pub(crate) fn declined_for_cap(declared: Option<u32>, cap: Option<u32>) -> Result<(), ConfigError> {
    let declared = declared.unwrap_or(STANDARD_UDP_SIZE_LIMIT);
    let cap = cap.unwrap_or(STANDARD_UDP_SIZE_LIMIT);
    if declared > cap {
        return Err(ConfigError::MaxUdpAboveCap { declared, cap });
    }
    Ok(())
}

/// How large this stream's datagrams say they are, as a receive buffer
/// size.
///
/// `MAXUDP` is the sender's own statement of its largest UDP *datagram*
/// (ADR 0035 decision 3: the UDP header is part of what it means), and it
/// is the only thing in a description that says how the pixels were cut
/// up. Honouring it is what lets a jumbo stream be received from its SDP
/// alone rather than from an SDP plus a phone call.
///
/// **`+ 8`, always** (TR-08): an older LunaLux sender's `MAXUDP` left the
/// UDP header out and is 8 short of its real datagram size (TR-07 measured
/// exactly this — `MAXUDP=8012` for an 8020-byte datagram). A receiver
/// cannot tell an old sender's declaration from a new one's, so it sizes
/// for the larger reading unconditionally; the 8 bytes this costs a
/// correctly-declaring sender are nothing against the buffer they already
/// share.
///
/// It only ever raises: a sender that declares small datagrams has said
/// nothing about what *else* might arrive on that group, and shrinking the
/// buffer below the standard MTU on its word would turn a neighbouring
/// stream's ordinary packets into truncated ones. And it stops at
/// [`MAX_DECLARED_PACKET_BUFFER_BYTES`], because a description is not a
/// wire: a claim larger than any Ethernet frame is capped, and if such
/// datagrams somehow arrive the RX counters report them as `truncated`
/// rather than the engine pre-allocating for a stream that cannot exist.
pub(crate) fn declared_packet_buffer_bytes(max_udp: Option<u32>) -> usize {
    let declared = max_udp.unwrap_or(0) as usize;
    declared.saturating_add(UDP_HEADER_LEN).clamp(
        DEFAULT_PACKET_BUFFER_BYTES,
        MAX_DECLARED_PACKET_BUFFER_BYTES,
    )
}

/// Size the receive pool so it holds about the same *bytes* whatever the
/// datagram size, the way TR-05 scaled the sender's TX pool from its
/// payload budget — [`DEFAULT_PACKET_POOL_BUFFERS`] at
/// [`DEFAULT_PACKET_BUFFER_BYTES`], fewer and bigger buffers for a jumbo
/// stream (TR-08). Without this, a jumbo wall held **1.5 GB** of receive
/// buffers against a standard one's 468 MB (TR-07) — the buffer grew with
/// `MAXUDP` but the count never came back down. [`MIN_PACKET_POOL_BUFFERS`]
/// is the floor a very large declaration cannot scale below.
pub(crate) fn scaled_packet_pool_buffers(buffer_bytes: usize) -> usize {
    (DEFAULT_PACKET_POOL_BUFFERS * DEFAULT_PACKET_BUFFER_BYTES / buffer_bytes.max(1))
        .max(MIN_PACKET_POOL_BUFFERS)
}

/// Map a declared ST 2110-20 format onto the engine's format.
///
/// The declining is the interesting part:
/// - a `sampling`/`depth`/geometry that describes a **compressed** essence
///   is refused first of all, by the encoding's name. Everything else in
///   an `a=fmtp` line means the same thing whether the bits are
///   compressed or not, so the sampling checks below cannot tell the two
///   apart — and a receiver that reached them would be deciding an
///   encoding question on a sampling field's evidence.
/// - `sampling` other than `YCbCr-4:2:2` and `depth` other than 10 are
///   refused, because there is no pgroup math for them (adding a format is a
///   compile-visible event in `st2110_core::format`, by design).
/// - `interlace` is refused, because field-2 row numbering has not been
///   verified against real hardware yet (st2110-core's open question); a
///   receiver that guessed would place the second field's rows on top of the
///   first's and call it a picture.
/// - `colorimetry` this crate does not know is *accepted* and reported as
///   [`Colorimetry::Unspecified`]. Colour encoding does not change a single
///   byte of the wire format; refusing a stream over it would be declining a
///   picture we can carry perfectly, and the consumer is told we don't know
///   rather than told a guess.
pub fn video_format_from_fmtp(fmtp: &VideoFmtp) -> Result<VideoFormat, ConfigError> {
    // Before anything else, and deliberately: this is the whole of the
    // fix. See `ConfigError::NeedsCodec` for what reaching the sampling
    // match with a compressed essence used to cost.
    if fmtp.encoding.needs_codec() {
        return Err(ConfigError::NeedsCodec {
            encoding: fmtp.encoding.encoding_name().to_string(),
        });
    }
    let pixel = match (&fmtp.sampling, fmtp.depth) {
        (Sampling::YCbCr422, 10) => PixelFormat::YCbCr422_10,
        (Sampling::YCbCr422, depth) => return Err(ConfigError::UnsupportedDepth { value: depth }),
        (sampling, _) => {
            return Err(ConfigError::UnsupportedSampling {
                value: sampling.to_string(),
            })
        }
    };
    if fmtp.interlace {
        return Err(ConfigError::UnsupportedInterlace);
    }
    let colorimetry = match &fmtp.colorimetry {
        Some(lunalux_sdp::model::Colorimetry::Bt601) => Colorimetry::Bt601,
        Some(lunalux_sdp::model::Colorimetry::Bt709) => Colorimetry::Bt709,
        Some(lunalux_sdp::model::Colorimetry::Bt2020) => Colorimetry::Bt2020,
        Some(lunalux_sdp::model::Colorimetry::Bt2100) => Colorimetry::Bt2100,
        _ => Colorimetry::Unspecified,
    };
    Ok(VideoFormat {
        pixel,
        colorimetry,
        scan: ScanMode::Progressive,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORACLE_SDP: &str = "\
v=0\r
o=- 888783702 2 IN IP4 10.0.0.2\r
s=SDI 1\r
t=0 0\r
m=video 5004 RTP/AVP 96\r
c=IN IP4 239.10.10.1/255\r
a=source-filter:incl IN IP4 239.10.10.1 10.0.0.2\r
a=rtpmap:96 raw/90000\r
a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r
a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r
a=mediaclk:direct=0\r
";

    /// The fixture's `a=fmtp` line, verbatim — the anchor the declining
    /// tests swap out and the jumbo tests extend.
    const ORACLE_FMTP: &str = "a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;";

    fn oracle_config() -> ReceiverConfig {
        let sdp = lunalux_sdp::parse(ORACLE_SDP).expect("fixture SDP parses");
        ReceiverConfig::from_stream_description(&sdp.description).expect("and is receivable")
    }

    /// The real Blackmagic SDP from `fixtures/` is the reference case: it
    /// must map with nothing left ambiguous.
    #[test]
    fn the_oracle_sdp_maps_to_a_complete_configuration() {
        let config = oracle_config();
        assert_eq!(config.name, "SDI 1");
        assert_eq!(
            config.bind,
            SocketAddrV4::new(Ipv4Addr::new(239, 10, 10, 1), 5004)
        );
        assert_eq!(config.sources, vec![Ipv4Addr::new(10, 0, 0, 2)]);
        assert_eq!(config.payload_type, Some(96));
        assert_eq!(config.width, 1920);
        assert_eq!(config.height, 1080);
        assert_eq!(config.frame_rate, Rational::new(60, 1));
        assert_eq!(config.format.pixel, PixelFormat::YCbCr422_10);
        assert_eq!(config.format.colorimetry, Colorimetry::Bt709);
        assert_eq!(config.format.scan, ScanMode::Progressive);
        assert_eq!(config.frame_bytes(), 1920 / 2 * 5 * 1080);
    }

    /// A jumbo stream has to be receivable from its description alone —
    /// that is the whole reason `MAXUDP` is written into it. A receiver
    /// that kept the 1500-byte default would hand every packet to
    /// reassembly with its tail missing.
    ///
    /// `8012` here is deliberately an *older* LunaLux sender's declaration
    /// (TR-07: it left out the UDP header, so an 8020-byte datagram was
    /// declared as 8012). The `+ 8` this receiver always adds is what
    /// keeps such a stream whole (TR-08) — see
    /// [`a_small_declared_datagram_size_does_not_shrink_the_receive_buffer`]
    /// for the `+ 8` applying uniformly, not just to jumbo sizes.
    #[test]
    fn a_declared_jumbo_datagram_size_sizes_the_receive_buffer() {
        let config =
            config_from_fmtp_line(&format!("{ORACLE_FMTP} MAXUDP=8012;")).expect("receivable");
        assert_eq!(config.packet_buffer_bytes, 8012 + 8);
        assert_eq!(config.declared_max_udp, Some(8012));
    }

    /// Only ever upward. A sender declaring small datagrams has said
    /// nothing about what else shares its group, and believing it would
    /// turn a neighbouring stream's ordinary packets into truncated ones.
    #[test]
    fn a_small_declared_datagram_size_does_not_shrink_the_receive_buffer() {
        let config =
            config_from_fmtp_line(&format!("{ORACLE_FMTP} MAXUDP=800;")).expect("receivable");
        assert_eq!(config.packet_buffer_bytes, DEFAULT_PACKET_BUFFER_BYTES);
        // And a description that says nothing keeps the default too — the
        // Blackmagic's own SDP is exactly that case.
        assert_eq!(
            oracle_config().packet_buffer_bytes,
            DEFAULT_PACKET_BUFFER_BYTES
        );
        assert_eq!(oracle_config().declared_max_udp, None);
    }

    /// A description is not a wire. A claim no Ethernet frame could carry
    /// must not make this engine allocate a pool for it.
    #[test]
    fn an_impossible_declared_datagram_size_is_capped() {
        let config =
            config_from_fmtp_line(&format!("{ORACLE_FMTP} MAXUDP=65535;")).expect("receivable");
        assert_eq!(config.packet_buffer_bytes, MAX_DECLARED_PACKET_BUFFER_BYTES);
    }

    /// TR-07's finding, fixed: a jumbo wall held 1.5 GB against a standard
    /// one's 468 MB because the pool never scaled down. The pool now holds
    /// about the same bytes at any declared size — checked against the
    /// worked example TR-07's own follow-up proposed (1.5 GB → ~250 MB).
    #[test]
    fn the_receive_pool_scales_down_for_a_jumbo_datagram_size() {
        let standard = oracle_config();
        assert_eq!(standard.packet_pool_buffers, DEFAULT_PACKET_POOL_BUFFERS);
        let standard_bytes = standard.packet_pool_buffers * standard.packet_buffer_bytes;

        let jumbo =
            config_from_fmtp_line(&format!("{ORACLE_FMTP} MAXUDP=8020;")).expect("receivable");
        assert_eq!(jumbo.packet_buffer_bytes, 8020 + 8);
        let jumbo_bytes = jumbo.packet_pool_buffers * jumbo.packet_buffer_bytes;

        // Within a few buffers' worth of the same total, not scaled by
        // count alone (which would leave the *bytes* six times bigger).
        let ratio = jumbo_bytes as f64 / standard_bytes as f64;
        assert!(
            (0.9..=1.3).contains(&ratio),
            "pool bytes should track each other: standard {standard_bytes}, jumbo {jumbo_bytes}"
        );
        assert!(
            jumbo.packet_pool_buffers < standard.packet_pool_buffers,
            "a bigger buffer must mean fewer of them: {} vs {}",
            jumbo.packet_pool_buffers,
            standard.packet_pool_buffers
        );
    }

    /// The floor holds even for a buffer size so large the ratio would
    /// otherwise scale the pool down to a handful of buffers.
    /// [`MAX_DECLARED_PACKET_BUFFER_BYTES`] keeps a *declaration* from
    /// reaching this on its own (65535 clamps to 9216 well above the
    /// floor), so the scaling function is exercised directly, the way a
    /// future, larger ceiling might reach it through `from_media` too.
    #[test]
    fn the_receive_pool_never_scales_below_its_floor() {
        assert_eq!(
            scaled_packet_pool_buffers(1_000_000),
            MIN_PACKET_POOL_BUFFERS
        );
    }

    /// ADR 0035 decision 5's receiver half: a stream that asks for more
    /// than this machine advertises is refused, by name, with both
    /// numbers — and a machine that has said nothing itself (`None`) is
    /// exactly as strict as one that explicitly said 1460.
    #[test]
    fn declined_for_cap_refuses_what_this_machine_does_not_take() {
        let standard = oracle_config();
        assert_eq!(standard.declined_for_cap(None), Ok(()));
        assert_eq!(standard.declined_for_cap(Some(8960)), Ok(()));

        let jumbo =
            config_from_fmtp_line(&format!("{ORACLE_FMTP} MAXUDP=8020;")).expect("receivable");
        assert_eq!(jumbo.declined_for_cap(Some(8960)), Ok(()));
        assert_eq!(
            jumbo.declined_for_cap(None),
            Err(ConfigError::MaxUdpAboveCap {
                declared: 8020,
                cap: 1460
            })
        );
        assert_eq!(
            jumbo.declined_for_cap(Some(1460)),
            Err(ConfigError::MaxUdpAboveCap {
                declared: 8020,
                cap: 1460
            })
        );
    }

    #[test]
    fn builders_override_the_defaults() {
        let config = oracle_config()
            .with_name("probe")
            .with_interface(InterfaceSelector::Name("en7".into()))
            .with_frame_buffers(3, 1)
            .with_packet_buffers(64, 1200, 128)
            .with_payload_type(None);
        assert_eq!(config.name, "probe");
        assert_eq!(config.interface, InterfaceSelector::Name("en7".into()));
        assert_eq!(config.frame_pool_frames, 3);
        assert_eq!(config.frame_queue_capacity, 1);
        assert_eq!(config.packet_pool_buffers, 64);
        assert_eq!(config.packet_buffer_bytes, 1200);
        assert_eq!(config.packet_queue_capacity, 128);
        assert_eq!(config.payload_type, None);
    }

    /// Every declining path, checked through the same door a device's SDP
    /// comes in by.
    fn config_from_fmtp_line(fmtp: &str) -> Result<ReceiverConfig, ConfigError> {
        let text = ORACLE_SDP.replace(ORACLE_FMTP, fmtp);
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        ReceiverConfig::from_stream_description(&sdp.description)
    }

    #[test]
    fn rgb_sampling_is_declined_by_name() {
        let err = config_from_fmtp_line(
            "a=fmtp:96 sampling=RGB; depth=10; width=1920; height=1080; exactframerate=60",
        )
        .unwrap_err();
        assert_eq!(
            err,
            ConfigError::UnsupportedSampling {
                value: "RGB".to_string()
            }
        );
    }

    #[test]
    fn eight_bit_depth_is_declined_by_name() {
        let err = config_from_fmtp_line(
            "a=fmtp:96 sampling=YCbCr-4:2:2; depth=8; width=1920; height=1080; exactframerate=60",
        )
        .unwrap_err();
        assert_eq!(err, ConfigError::UnsupportedDepth { value: 8 });
    }

    #[test]
    fn interlaced_transport_is_declined_until_it_can_be_verified() {
        let err = config_from_fmtp_line(
            "a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; exactframerate=30; interlace",
        )
        .unwrap_err();
        assert_eq!(err, ConfigError::UnsupportedInterlace);
    }

    #[test]
    fn an_odd_width_is_declined_with_the_geometry_it_came_from() {
        let err = config_from_fmtp_line(
            "a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1921; height=1080; exactframerate=60",
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::UnsupportedGeometry {
                    width: 1921,
                    height: 1080,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn an_unknown_colorimetry_is_carried_as_unspecified_not_refused() {
        let config = config_from_fmtp_line(
            "a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; exactframerate=50; colorimetry=SOMETHING-NEW",
        )
        .expect("colour encoding does not change the bytes we carry");
        assert_eq!(config.format.colorimetry, Colorimetry::Unspecified);
        assert_eq!(config.width, 1280);
    }

    #[test]
    fn a_missing_fmtp_line_is_declined_by_section() {
        let text = ORACLE_SDP
            .lines()
            .filter(|l| !l.starts_with("a=fmtp"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert_eq!(err, ConfigError::MissingVideoFormat { index: 0 });
    }

    #[test]
    fn a_non_90khz_clock_is_declined() {
        let text = ORACLE_SDP.replace("a=rtpmap:96 raw/90000", "a=rtpmap:96 raw/48000");
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert_eq!(
            err,
            ConfigError::UnsupportedClockRate {
                payload_type: 96,
                clock_rate: 48_000
            }
        );
    }

    #[test]
    fn an_exclusive_source_filter_is_declined() {
        let text = ORACLE_SDP.replace(
            "a=source-filter:incl IN IP4 239.10.10.1 10.0.0.2",
            "a=source-filter:excl IN IP4 239.10.10.1 10.0.0.2",
        );
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert_eq!(err, ConfigError::ExclusiveSourceFilter);
    }

    #[test]
    fn a_wildcard_source_filter_means_any_source() {
        let text = ORACLE_SDP.replace(
            "a=source-filter:incl IN IP4 239.10.10.1 10.0.0.2",
            "a=source-filter:incl IN IP4 239.10.10.1 *",
        );
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let config = ReceiverConfig::from_stream_description(&sdp.description).unwrap();
        assert!(
            config.sources.is_empty(),
            "an ASM join, not a broken SSM one"
        );
    }

    /// **T-02's mis-accept table, as a regression test.** Every row of it:
    ///
    /// | the stream | `from_stream_description` said, before C-06 |
    /// |---|---|
    /// | `video/pyrowave`, 4:2:2 | `Ok(...)` — accepted as if it were raw |
    /// | `video/pyrowave`, 4:4:4 | `UnsupportedSampling { "YCbCr-4:4:4" }` |
    /// | `video/pyrowave`, 4:2:0 | `UnsupportedSampling { "YCbCr-4:2:0" }` |
    ///
    /// The first row is the dangerous one — a joined stream whose coded
    /// payloads were placed as SRD — and the other two are the misleading
    /// ones, blaming a sampling field for an encoding this path does not
    /// handle. All three are now the same refusal, and it names the
    /// encoding.
    #[test]
    fn a_compressed_stream_is_refused_by_its_encoding_and_never_mis_received() {
        for sampling in ["YCbCr-4:2:2", "YCbCr-4:4:4", "YCbCr-4:2:0"] {
            let text = ORACLE_SDP
                .replace("a=rtpmap:96 raw/90000", "a=rtpmap:96 pyrowave/90000")
                .replace(
                    ORACLE_FMTP,
                    &ORACLE_FMTP.replace("sampling=YCbCr-4:2:2", &format!("sampling={sampling}")),
                );
            let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
            let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
            assert_eq!(
                err,
                ConfigError::NeedsCodec {
                    encoding: "pyrowave".to_string()
                },
                "a {sampling} compressed stream must be refused by its encoding"
            );
            // The message is the point: it says what the stream is and
            // what would decode it, and says nothing about sampling.
            let said = err.to_string();
            assert!(said.contains("video/pyrowave"), "{said}");
            assert!(said.contains("--codec-dir"), "{said}");
            assert!(!said.contains("sampling"), "{said}");
        }
    }

    /// An encoding this crate has no table row for is still not raw, and
    /// is refused the same way rather than being read as pgroups. The
    /// null codec's own `video/lunalux-null` is exactly this case, which
    /// is what makes it a fixture rather than a hypothetical.
    #[test]
    fn an_unknown_encoding_name_is_refused_by_name_too() {
        let text = ORACLE_SDP.replace("a=rtpmap:96 raw/90000", "a=rtpmap:96 lunalux-null/90000");
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert_eq!(
            err,
            ConfigError::NeedsCodec {
                encoding: "lunalux-null".to_string()
            }
        );
    }

    /// The other direction, unchanged: `raw` is this path's business and a
    /// description with no `a=rtpmap` at all parses as raw, so neither
    /// gains a refusal it did not have.
    #[test]
    fn raw_and_rtpmap_less_descriptions_are_untouched() {
        assert_eq!(oracle_config().width, 1920);
        let text = ORACLE_SDP
            .lines()
            .filter(|l| !l.starts_with("a=rtpmap"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        ReceiverConfig::from_stream_description(&sdp.description)
            .expect("no a=rtpmap is an uncompressed stream, as it always was");
    }

    #[test]
    fn an_audio_only_sdp_is_declined_as_not_video() {
        let text = "\
v=0\r
o=- 1 1 IN IP4 10.0.0.2\r
s=audio\r
t=0 0\r
m=audio 5004 RTP/AVP 97\r
c=IN IP4 239.10.10.2/255\r
a=rtpmap:97 L24/48000/8\r
";
        let sdp = lunalux_sdp::parse(text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert!(
            matches!(err, ConfigError::NotVideo { index: 0, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn an_inactive_port_is_declined() {
        let text = ORACLE_SDP.replace("m=video 5004", "m=video 0");
        let sdp = lunalux_sdp::parse(&text).expect("SDP parses");
        let err = ReceiverConfig::from_stream_description(&sdp.description).unwrap_err();
        assert_eq!(err, ConfigError::InactivePort { index: 0 });
    }
}
