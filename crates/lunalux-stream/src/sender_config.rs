//! What a sender session is, and the SDP that says so out loud.
//!
//! [`ReceiverConfig`](crate::ReceiverConfig) is built by *reading* an SDP:
//! a description arrives and the engine decides whether it can honour it.
//! A sender runs the other way — the configuration is the primary fact and
//! the SDP is generated from it — so the rule that shapes this module is
//! the mirror of that one: **a sender declares what it is, never what it
//! wishes it were.**
//!
//! Three declarations in particular are the whole point of ADR 0010's
//! sender half, and every one of them is derived here rather than
//! configured:
//!
//! - **`TP=2110TPW`**, never `2110TPN`. ADR 0008 clause 4: strict ST
//!   2110-21 narrow-sender conformance is not reachable in software on
//!   macOS, *measured*, so claiming it would be a lie with a certificate.
//!   [`TP_MODE`] is a constant for that reason — there is no knob.
//! - **`a=ts-refclk`** follows the timebase's own
//!   [`ClockQuality`](lunalux_timebase::ClockQuality). Free-running says
//!   `localmac=<mac>` (RFC 7273): our clock is nobody's but this host's,
//!   and the MAC is what lets a receiver tell two streams sharing one
//!   sender's clock from two that merely look alike. Locked or in holdover
//!   says `ptp=traceable`.
//! - **`a=rtcp:<port>`** (RFC 3605), stated rather than left to the
//!   even/odd convention — ADR 0010 decision 2.
//!
//! Everything else is exact: the geometry and rate we actually packetize
//! at, the payload type we actually stamp, the group and TTL the socket is
//! actually opened with.

use std::net::{Ipv4Addr, SocketAddrV4};

use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::{
    self, AddrType, ConnectionData, Direction, FilterMode, MediaClk, MediaClkKind,
    MediaDescription, MediaType, Origin, PackingMode, Rational, Rtcp, RtpMap, Sampling,
    SourceFilter, StreamDescription, Timing, TpMode, TsRefClk, TsRefClkSource, VideoFmtp,
};
use lunalux_timebase::{ClockQuality, ClockState};
use st2110_core::format::{Colorimetry, PixelFormat, ScanMode, VideoFormat};
use st2110_core::scanline;

use crate::error::ConfigError;

/// The traffic-shaping class a LunaLux sender declares, always.
///
/// ADR 0008 clause 4, in one constant: we are a wide sender because that
/// is what the platform can do, and a narrow claim would be one no
/// measurement of ours supports. See the module docs.
pub const TP_MODE: TpMode = TpMode::Wide;

/// The `SSN` (SMPTE standard number) every 2110-20 flow we emit carries.
pub const SMPTE_STANDARD_NUMBER: &str = "ST2110-20:2017";

/// Default 2110-20 payload budget, bytes: the RTP payload each datagram
/// carries, extended sequence number and SRD headers included.
///
/// 1208 is not arbitrary. A 1080p row of 4:2:2 10-bit is 4800 bytes; a
/// budget of 1208 leaves 1200 bytes of pixels after the 2-byte extended
/// sequence number and one 6-byte SRD header, so a row divides into
/// exactly four equal packets and a frame into 4320 — the same 4320 that
/// makes 1080p60 the 259,200 packets/second M4-01 paced and M2-06
/// received. On the wire that is a 1220-byte datagram, comfortably inside
/// a 1500-byte MTU with room for the IP and UDP headers.
pub const DEFAULT_PAYLOAD_BUDGET: usize = 1208;

/// Default frame pool for a sender: one frame the producer is filling, up
/// to [`DEFAULT_SEND_QUEUE_CAPACITY`] queued, one being packetized, one of
/// slack.
pub const DEFAULT_SEND_POOL_FRAMES: usize = 5;

/// Default submit-queue depth. Deliberately shallow: a sender's queue is
/// latency, not safety. Two frames is enough to cover a producer that
/// hiccups for a frame period and short enough that a producer which falls
/// behind for real sends the *current* picture rather than a backlog.
pub const DEFAULT_SEND_QUEUE_CAPACITY: usize = 2;

/// Default TX packet pool. Twice the queue, because a buffer is checked
/// out from the moment this session fills it until the TX thread has sent
/// it (M4-01's sizing note).
pub const DEFAULT_TX_POOL_BUFFERS: usize = 16_384;

/// Default TX queue depth: ~32 ms of lookahead at 1080p60, which is also
/// what bounds how far ahead of the media clock a sender session may run.
pub const DEFAULT_TX_QUEUE_CAPACITY: usize = 8192;

/// Default bytes per TX packet buffer — one MTU.
pub const DEFAULT_TX_BUFFER_BYTES: usize = 1500;

/// Default interval between RTCP Sender Reports, nanoseconds.
///
/// RFC 3550's fixed minimum is 5 s, and its real rule is the bandwidth
/// one: RTCP should stay near 5% of the session's traffic. One report of
/// ~80 bytes a second against a 3 Gb/s video flow is nine orders of
/// magnitude under that, and a receiver that has just joined should not
/// have to wait five seconds to learn the RTP↔clock mapping it needs
/// (ADR 0010 decision 2), so one second it is.
pub const DEFAULT_RTCP_INTERVAL_NS: u64 = 1_000_000_000;

/// Total lines per frame for a declared active height, per the SMPTE
/// raster standards — the denominator of the gapped model's active
/// fraction.
///
/// A 2110-20 sender does not spread a frame's packets across the whole
/// frame period: it spreads them across the *active* part and is quiet for
/// the blanking interval, because that is when a real raster has pixels.
/// 1080 active lines of 1125 means the packets of a 16.67 ms frame go out
/// over 16.0 ms.
///
/// `None` for a geometry not in the table, which [`SenderConfig`] reads as
/// "spread across the whole frame period" — honest for a raster nobody
/// standardised a blanking interval for, and overridable with
/// [`SenderConfig::with_total_lines`].
pub fn total_lines_for_height(height: u32) -> Option<u32> {
    Some(match height {
        480 | 486 => 525,
        576 => 625,
        720 => 750,
        1080 => 1125,
        2160 => 2250,
        4320 => 4500,
        _ => return None,
    })
}

/// Everything a sender session needs to know, with nothing left to
/// interpret — and everything its SDP will say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderConfig {
    /// A name for logs, and the SDP session name (`s=`).
    pub name: String,
    /// Multicast group (or unicast destination) and RTP port.
    pub destination: SocketAddrV4,
    /// Which interface to send on. Naming one is effectively mandatory on
    /// a multi-homed host, and it is also where the `localmac` clock
    /// identity comes from.
    pub interface: InterfaceSelector,
    /// Multicast TTL, and the `/<ttl>` suffix on the SDP's `c=` line.
    pub ttl: u32,
    /// Whether the IP stack loops our own multicast back to sockets on
    /// this host. Off by default, as `lunalux-net` ships it (M4-01): a
    /// stream this host originated is not a stream this host received.
    /// Loopback tests turn it on deliberately.
    pub multicast_loop: bool,
    /// The RTP payload type stamped on every packet and declared in
    /// `a=rtpmap`/`a=fmtp`.
    pub payload_type: u8,
    /// RTP SSRC. Also this stream's identity in its RTCP Sender Reports.
    pub ssrc: u32,
    /// Where RTCP Sender Reports go, or `None` to emit none. Defaults to
    /// the RTP port plus one (ADR 0010 decision 2).
    pub rtcp_port: Option<u16>,
    /// Nanoseconds between Sender Reports.
    pub rtcp_interval_ns: u64,
    /// What the pixels are.
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    /// The rate this sender's media clock runs at, exactly — a rational,
    /// so 60000/1001 is 60000/1001 and not 59.94.
    pub frame_rate: Rational,
    /// Total lines per frame, active plus blanking. The gapped model's
    /// denominator; see [`total_lines_for_height`].
    pub total_lines: u32,
    /// Bytes of RTP payload per datagram. See [`DEFAULT_PAYLOAD_BUDGET`].
    pub payload_budget: usize,
    /// `a=mediaclk:direct=<offset>`: the RTP timestamp this stream's media
    /// clock reads at the reference clock's own zero. The session's RTP
    /// timestamps are exactly `offset + 90 kHz ticks of media time`, which
    /// is what makes `direct` a true statement rather than a formality.
    pub rtp_offset: u32,
    /// The `o=` line's session version, which IS-05 bumps when a staged
    /// change is activated. Nothing in M4 changes it; it exists so that a
    /// sender whose description is re-published can say it changed.
    pub sdp_version: u64,
    /// The hardware address this host's free-running clock is identified
    /// by in `a=ts-refclk:localmac`. `None` asks
    /// [`Engine::add_sender`](crate::Engine::add_sender) to find one.
    pub local_mac: Option<[u8; 6]>,
    /// Frame buffers to allocate up front.
    pub frame_pool_frames: usize,
    /// Frames the submit queue holds before it starts evicting the oldest.
    pub frame_queue_capacity: usize,
    /// Packet buffers to allocate up front.
    pub packet_pool_buffers: usize,
    /// Bytes per packet buffer.
    pub packet_buffer_bytes: usize,
    /// Session → TX thread queue depth. Also the bound on how far ahead of
    /// the media clock this session may work.
    pub packet_queue_capacity: usize,
    /// TX burst period, nanoseconds (ADR 0008/0009). `None` takes
    /// `lunalux-net`'s default.
    pub burst_period_ns: Option<u64>,
}

impl SenderConfig {
    /// A sender for `destination`, at this format, geometry and rate.
    ///
    /// Everything a sender can decline, it declines here — before a socket
    /// is opened or a thread is spawned, naming the field at fault, in the
    /// same spirit as `ReceiverConfig::from_stream_description`.
    pub fn new(
        destination: SocketAddrV4,
        format: VideoFormat,
        width: u32,
        height: u32,
        frame_rate: Rational,
    ) -> Result<Self, ConfigError> {
        if frame_rate.num == 0 || frame_rate.den == 0 {
            return Err(ConfigError::InvalidFrameRate {
                num: frame_rate.num,
                den: frame_rate.den,
            });
        }
        // The one scan mode this crate can packetize. Sending interlaced
        // would mean deciding field-2 row numbering, which the receive
        // side declines for exactly the same reason: it is unverified
        // against real hardware.
        if format.scan != ScanMode::Progressive {
            return Err(ConfigError::UnsupportedScanForSender {
                scan: format.scan.to_string(),
            });
        }
        format
            .frame_bytes(width, height)
            .map_err(|source| ConfigError::UnsupportedGeometry {
                width,
                height,
                source,
            })?;
        if destination.port() == 0 {
            return Err(ConfigError::InactivePort { index: 0 });
        }

        Ok(Self {
            name: format!("{}:{}", destination.ip(), destination.port()),
            destination,
            interface: InterfaceSelector::Default,
            ttl: lunalux_net::DEFAULT_MULTICAST_TTL,
            multicast_loop: false,
            payload_type: 96,
            ssrc: default_ssrc(destination),
            rtcp_port: destination.port().checked_add(1),
            rtcp_interval_ns: DEFAULT_RTCP_INTERVAL_NS,
            format,
            width,
            height,
            total_lines: total_lines_for_height(height).unwrap_or(height),
            frame_rate,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
            rtp_offset: 0,
            sdp_version: 1,
            local_mac: None,
            frame_pool_frames: DEFAULT_SEND_POOL_FRAMES,
            frame_queue_capacity: DEFAULT_SEND_QUEUE_CAPACITY,
            packet_pool_buffers: DEFAULT_TX_POOL_BUFFERS,
            packet_buffer_bytes: DEFAULT_TX_BUFFER_BYTES,
            packet_queue_capacity: DEFAULT_TX_QUEUE_CAPACITY,
            burst_period_ns: None,
        })
    }

    /// Send on a specific interface.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Override the name used in diagnostics and in the SDP's `s=` line.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Stamp this payload type, and declare it.
    pub fn with_payload_type(mut self, payload_type: u8) -> Self {
        self.payload_type = payload_type;
        self
    }

    /// Use this SSRC rather than the one derived from the destination.
    pub fn with_ssrc(mut self, ssrc: u32) -> Self {
        self.ssrc = ssrc;
        self
    }

    /// Send Sender Reports to this port, or `None` for none at all.
    pub fn with_rtcp_port(mut self, port: Option<u16>) -> Self {
        self.rtcp_port = port;
        self
    }

    /// Report this often, in nanoseconds.
    pub fn with_rtcp_interval_ns(mut self, ns: u64) -> Self {
        self.rtcp_interval_ns = ns;
        self
    }

    /// Multicast TTL, which is also the `c=` line's `/<ttl>`.
    pub fn with_ttl(mut self, ttl: u32) -> Self {
        self.ttl = ttl;
        self
    }

    /// Let the IP stack loop our own multicast back to this host. Off by
    /// default; a same-host loopback test is what turns it on.
    pub fn with_multicast_loop(mut self, loop_back: bool) -> Self {
        self.multicast_loop = loop_back;
        self
    }

    /// Override the raster's total line count (the gapped model's
    /// denominator). Equal to `height` means "no blanking": packets spread
    /// across the entire frame period.
    pub fn with_total_lines(mut self, total_lines: u32) -> Self {
        self.total_lines = total_lines;
        self
    }

    /// Bytes of RTP payload per datagram.
    pub fn with_payload_budget(mut self, bytes: usize) -> Self {
        self.payload_budget = bytes;
        self
    }

    /// Identify this host's free-running clock by this MAC in
    /// `a=ts-refclk:localmac`.
    pub fn with_local_mac(mut self, mac: Option<[u8; 6]>) -> Self {
        self.local_mac = mac;
        self
    }

    /// The RTP timestamp offset declared as `a=mediaclk:direct=`.
    pub fn with_rtp_offset(mut self, offset: u32) -> Self {
        self.rtp_offset = offset;
        self
    }

    /// Size the frame pool and the submit queue. The pool must exceed the
    /// queue: something has to be left for the producer to fill.
    pub fn with_frame_buffers(mut self, frames: usize, queue_capacity: usize) -> Self {
        self.frame_pool_frames = frames;
        self.frame_queue_capacity = queue_capacity;
        self
    }

    /// Size the packet pool and the session → TX queue.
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

    /// Wake the TX thread this often (ADR 0008's knob: CPU versus burst
    /// smoothness).
    pub fn with_burst_period_ns(mut self, ns: u64) -> Self {
        self.burst_period_ns = Some(ns);
        self
    }

    /// Bytes in one frame of this configuration's format and geometry.
    /// Cannot fail: the geometry was validated when the config was built.
    pub fn frame_bytes(&self) -> usize {
        self.format
            .frame_bytes(self.width, self.height)
            .unwrap_or_default()
    }

    /// The exact frame period in nanoseconds, rounded to the nearest
    /// nanosecond. Reporting only — the session computes each frame's
    /// instant from its index and the rational, so this never accumulates.
    pub fn frame_period_ns(&self) -> u64 {
        let num = self.frame_rate.num.max(1) as u128;
        let den = self.frame_rate.den.max(1) as u128;
        ((1_000_000_000u128 * den + num / 2) / num) as u64
    }

    /// The span of a frame period this sender actually puts packets in:
    /// `frame period × active lines / total lines`, the gapped model.
    pub fn active_window_ns(&self) -> u64 {
        let total = self.total_lines.max(self.height).max(1) as u128;
        let active = self.height.max(1) as u128;
        ((self.frame_period_ns() as u128 * active) / total) as u64
    }

    /// Check what a session would check before it starts: that the payload
    /// budget can carry this geometry at all.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.frame_pool_frames <= self.frame_queue_capacity {
            return Err(ConfigError::InvalidSendPool {
                reason: "the frame pool must hold more frames than the submit queue, or a full \
                         queue leaves the producer nothing to fill",
            });
        }
        if self.payload_budget + st2110_core::rtp::FIXED_HEADER_LEN > self.packet_buffer_bytes {
            return Err(ConfigError::PayloadBudgetExceedsBuffer {
                budget: self.payload_budget,
                buffer: self.packet_buffer_bytes,
            });
        }
        // Constructing a packetizer is the honest test of the budget: it
        // is the code that will have to live with it.
        let probe = vec![0u8; self.frame_bytes()];
        scanline::Packetizer::new(self.width, self.height, false, &probe, self.payload_budget)
            .map_err(|source| ConfigError::UnsupportedPayloadBudget {
                budget: self.payload_budget,
                source,
            })?;
        Ok(())
    }

    /// The SDP for this sender, as a typed description.
    ///
    /// `origin` is the local address the flow leaves from (the `o=` line's
    /// unicast address and the `a=source-filter` source); `clock` is what
    /// the session's timebase says about itself, which decides
    /// `a=ts-refclk` — see the module docs.
    pub fn to_stream_description(
        &self,
        origin: Ipv4Addr,
        clock: &ClockQuality,
    ) -> StreamDescription {
        let group = *self.destination.ip();
        let ts_refclk = self.ts_refclk(clock).into_iter().collect();

        let media = MediaDescription {
            media_type: MediaType::Video,
            port: self.destination.port(),
            port_count: None,
            proto: "RTP/AVP".to_string(),
            fmt: vec![self.payload_type],
            media_info: None,
            connection: Some(ConnectionData {
                addr_type: AddrType::IP4,
                address: group.to_string(),
                // The `/<ttl>` suffix is IPv4-multicast-only, per RFC 8866.
                ttl: group.is_multicast().then(|| self.ttl.min(255) as u8),
                num_addresses: None,
            }),
            // Source-specific by declaration as well as by intent: a
            // receiver reading this joins (S,G), which is what keeps one
            // group's senders from being confused for another's.
            source_filter: group.is_multicast().then(|| SourceFilter {
                mode: FilterMode::Incl,
                net_type: "IN".to_string(),
                addr_type: AddrType::IP4,
                dest_address: group.to_string(),
                src_addresses: vec![origin.to_string()],
            }),
            rtcp: self.rtcp_port.map(|port| Rtcp {
                port,
                address: None,
            }),
            mid: None,
            rtpmap: vec![RtpMap {
                payload_type: self.payload_type,
                encoding_name: "raw".to_string(),
                clock_rate: st2110_core::VIDEO_RTP_CLOCK_HZ,
                encoding_params: None,
            }],
            payload_type: Some(self.payload_type),
            video_format: Some(self.video_fmtp()),
            audio_format: None,
            ts_refclk,
            mediaclk: Some(MediaClk {
                kind: MediaClkKind::Direct {
                    offset: self.rtp_offset,
                },
            }),
            // No `a=ssrc` line: the receivers this project cares about
            // key on the transport address, and RFC 5576 lines exist in
            // the model for *reading* other devices' files.
            ssrc: Vec::new(),
            direction: Some(Direction::SendOnly),
            unknown_attributes: Vec::new(),
            other_lines: Vec::new(),
        };

        StreamDescription {
            origin: Origin {
                username: "-".to_string(),
                sess_id: u64::from(self.ssrc).to_string(),
                sess_version: self.sdp_version.to_string(),
                net_type: "IN".to_string(),
                addr_type: AddrType::IP4,
                unicast_address: origin.to_string(),
            },
            session_name: self.name.clone(),
            session_info: None,
            timing: vec![Timing { start: 0, stop: 0 }],
            connection: None,
            group_dup: None,
            session_attributes: Vec::new(),
            other_session_lines: Vec::new(),
            media: vec![media],
        }
    }

    /// The same thing as text.
    pub fn to_sdp_string(&self, origin: Ipv4Addr, clock: &ClockQuality) -> String {
        self.to_stream_description(origin, clock).to_sdp_string()
    }

    /// The declared format, spelled the way SDP spells it.
    fn video_fmtp(&self) -> VideoFmtp {
        let (sampling, depth) = match self.format.pixel {
            // Adding a pixel format is a compile-visible event here too:
            // a format with no SDP spelling must not be sendable.
            PixelFormat::YCbCr422_10 => (Sampling::YCbCr422, 10),
        };
        VideoFmtp {
            sampling,
            depth,
            width: self.width,
            height: self.height,
            exactframerate: self.frame_rate,
            // `Unspecified` means we were never told, and an SDP that
            // omits `colorimetry` says exactly that. Guessing BT709 here
            // would be inventing a fact about someone else's pixels.
            colorimetry: sdp_colorimetry(self.format.colorimetry),
            packing_mode: Some(PackingMode::General),
            smpte_standard_number: Some(SMPTE_STANDARD_NUMBER.to_string()),
            tp_mode: Some(TP_MODE),
            troff: None,
            cmax: None,
            // The largest datagram this sender actually emits, RTP header
            // included — derived, like everything else here, rather than
            // configured. It is the one number a receiver cannot recover
            // from the picture: geometry says how many bytes a frame is,
            // never how they were cut up, and a receive buffer sized for
            // 1500 truncates every packet of an 8000-byte-budget stream.
            // Declaring it is what makes a jumbo stream readable by
            // someone who was only handed the file (TR-05).
            max_udp: Some(
                (self.payload_budget + st2110_core::rtp::FIXED_HEADER_LEN).min(u32::MAX as usize)
                    as u32,
            ),
            interlace: false,
            segmented: false,
            unrecognized: Vec::new(),
        }
    }

    /// What this sender's clock is, in RFC 7273's vocabulary.
    ///
    /// `None` when we are free-running and cannot name the host — an
    /// honest silence, because `localmac` without a MAC identifies
    /// nothing. Everything else about the stream is still declared.
    fn ts_refclk(&self, clock: &ClockQuality) -> Option<TsRefClk> {
        let source = match clock.state {
            // `ptp=traceable` rather than `ptp=<gmid>`: the timebase
            // contract reports *that* a clock is disciplined, not which
            // grandmaster disciplines it, and inventing an identifier for
            // one would be worse than declining to name it.
            ClockState::Locked | ClockState::Holdover => TsRefClkSource::PtpTraceable,
            ClockState::FreeRunning => TsRefClkSource::LocalMac {
                mac: format_mac(self.local_mac?),
            },
        };
        Some(TsRefClk { source })
    }
}

/// RFC 7273 spells a MAC as six upper-case hex octets separated by dashes.
pub(crate) fn format_mac(mac: [u8; 6]) -> String {
    let mut out = String::with_capacity(17);
    for (i, byte) in mac.iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        out.push_str(&format!("{byte:02X}"));
    }
    out
}

/// Engine colorimetry → the SDP `colorimetry` parameter, with
/// `Unspecified` mapping to an omitted parameter rather than a guess.
fn sdp_colorimetry(colorimetry: Colorimetry) -> Option<model::Colorimetry> {
    Some(match colorimetry {
        Colorimetry::Bt601 => model::Colorimetry::Bt601,
        Colorimetry::Bt709 => model::Colorimetry::Bt709,
        Colorimetry::Bt2020 => model::Colorimetry::Bt2020,
        Colorimetry::Bt2100 => model::Colorimetry::Bt2100,
        Colorimetry::Unspecified => return None,
    })
}

/// An SSRC derived from the flow's own address.
///
/// RFC 3550 wants SSRCs drawn at random so two senders in a session are
/// unlikely to collide. Two LunaLux senders that collide are two senders
/// on the same group and port, which is a configuration mistake this
/// hashing makes visible rather than hides — and a deterministic SSRC
/// means a restarted sender keeps its identity and a test can assert one.
/// Override it with [`SenderConfig::with_ssrc`].
fn default_ssrc(destination: SocketAddrV4) -> u32 {
    // FNV-1a over the four address bytes and the port: small, no
    // dependency, and adequate for spreading distinct flows apart.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in destination
        .ip()
        .octets()
        .iter()
        .chain(destination.port().to_be_bytes().iter())
    {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::{SystemTimeBase, TimeBase};

    const MAC: [u8; 6] = [0x64, 0x4b, 0xf0, 0x14, 0x1f, 0x50];

    fn config() -> SenderConfig {
        SenderConfig::new(
            SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 1), 5004),
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            1920,
            1080,
            Rational::new(60, 1),
        )
        .expect("1080p60 4:2:2 10-bit is sendable")
        .with_local_mac(Some(MAC))
    }

    fn free_running() -> ClockQuality {
        SystemTimeBase::new().quality()
    }

    /// The whole point of the module: what the generated SDP says about
    /// timing, spelled out field by field so that a change to any of it
    /// is a deliberate act.
    #[test]
    fn a_free_running_sender_declares_wide_timing_and_a_local_clock() {
        let text = config().to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());

        assert!(text.contains("TP=2110TPW"), "{text}");
        assert!(
            !text.contains("2110TPN"),
            "a narrow claim is one no measurement supports: {text}"
        );
        assert!(
            text.contains("a=ts-refclk:localmac=64-4B-F0-14-1F-50"),
            "{text}"
        );
        assert!(text.contains("a=mediaclk:direct=0"), "{text}");
        assert!(text.contains("a=rtcp:5005"), "{text}");
        assert!(text.contains("a=sendonly"), "{text}");
        assert!(text.contains("c=IN IP4 239.100.0.1/64"), "{text}");
        assert!(
            text.contains("a=source-filter: incl IN IP4 239.100.0.1 10.0.0.100"),
            "{text}"
        );
        assert!(text.contains("a=rtpmap:96 raw/90000"), "{text}");
        assert!(
            text.contains("width=1920")
                && text.contains("height=1080")
                && text.contains("exactframerate=60"),
            "{text}"
        );
    }

    /// The generated SDP has to survive our own front door: parse with no
    /// warnings, and configure a receiver that agrees with the sender
    /// about every field they share.
    #[test]
    fn the_generated_sdp_round_trips_through_our_own_parser_and_receiver_config() {
        let config = config();
        let text = config.to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        let outcome = lunalux_sdp::parse(&text).expect("our own SDP parses");
        assert!(
            outcome.warnings.is_empty(),
            "a sender that warns its own parser is not describing itself well: {:?}\n{text}",
            outcome.warnings
        );
        assert_eq!(
            outcome.description.to_sdp_string(),
            text,
            "generate → parse → generate is not a fixed point"
        );

        let receiver = crate::ReceiverConfig::from_stream_description(&outcome.description)
            .expect("what we send, we can receive");
        assert_eq!(receiver.bind, config.destination);
        assert_eq!(receiver.width, config.width);
        assert_eq!(receiver.height, config.height);
        assert_eq!(receiver.frame_rate, config.frame_rate);
        assert_eq!(receiver.format, config.format);
        assert_eq!(receiver.payload_type, Some(config.payload_type));
        assert_eq!(receiver.sources, vec![Ipv4Addr::new(10, 0, 0, 100)]);
    }

    /// An unknown colorimetry is not a guess. The receiver's own rule is
    /// that colour encoding never changes a byte of the wire format; the
    /// sender's mirror of it is to stay quiet rather than claim BT709.
    #[test]
    fn unspecified_colorimetry_is_omitted_rather_than_guessed() {
        let mut config = config();
        config.format = VideoFormat::ycbcr422_10(Colorimetry::Unspecified);
        let text = config.to_sdp_string(Ipv4Addr::LOCALHOST, &free_running());
        assert!(!text.contains("colorimetry"), "{text}");
        let outcome = lunalux_sdp::parse(&text).expect("parses");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }

    /// Without a MAC there is no honest `localmac`, so there is no
    /// `ts-refclk` at all — and everything else is still declared.
    #[test]
    fn a_sender_that_cannot_name_its_clock_says_nothing_rather_than_something_false() {
        let config = config().with_local_mac(None);
        let text = config.to_sdp_string(Ipv4Addr::LOCALHOST, &free_running());
        assert!(!text.contains("ts-refclk"), "{text}");
        assert!(text.contains("a=mediaclk:direct=0"), "{text}");
        let outcome = lunalux_sdp::parse(&text).expect("parses");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }

    /// A locked clock says so, and says it the only way the timebase
    /// contract lets it: traceable, not a grandmaster id we do not have.
    #[test]
    fn tmp_emit_fixture() {
        print!(
            "{}",
            config().to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running())
        );
    }

    /// The datagram size is the one thing about a stream that geometry
    /// cannot imply, and the only way a receiver handed nothing but this
    /// file can size its buffers. It follows the budget, at the default
    /// and when raised (TR-05).
    #[test]
    fn the_description_declares_the_size_of_the_datagrams_it_sends() {
        let sdp = config().to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(
            sdp.contains(&format!(
                "MAXUDP={}",
                DEFAULT_PAYLOAD_BUDGET + st2110_core::rtp::FIXED_HEADER_LEN
            )),
            "{sdp}"
        );

        let jumbo = config()
            .with_payload_budget(8000)
            .to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(jumbo.contains("MAXUDP=8012"), "{jumbo}");
    }

    #[test]
    fn a_locked_clock_declares_ptp_traceable() {
        let locked = ClockQuality {
            state: ClockState::Locked,
            est_error: None,
            source: "sw-ptp".to_string(),
        };
        let text = config().to_sdp_string(Ipv4Addr::LOCALHOST, &locked);
        assert!(text.contains("a=ts-refclk:ptp=traceable"), "{text}");
    }

    /// The gapped model, in numbers: 1080 active lines of 1125 means the
    /// packets of a 16.67 ms frame go out over 16.0 ms.
    #[test]
    fn the_active_window_is_the_frame_period_times_the_active_fraction() {
        let config = config();
        assert_eq!(config.total_lines, 1125);
        assert_eq!(config.frame_period_ns(), 16_666_667);
        assert_eq!(config.active_window_ns(), 16_666_667 * 1080 / 1125);

        // A geometry with no standard raster spreads across the whole
        // period rather than inventing a blanking interval for it.
        let odd = SenderConfig::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5004),
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            64,
            4,
            Rational::new(60, 1),
        )
        .unwrap();
        assert_eq!(odd.total_lines, 4);
        assert_eq!(odd.active_window_ns(), odd.frame_period_ns());
    }

    /// 1208 bytes of payload is what makes a 1080p row four equal packets
    /// and a frame 4320 of them — the constant the whole M4 measurement
    /// chain is expressed in.
    #[test]
    fn the_default_payload_budget_divides_a_1080p_row_into_four() {
        let config = config();
        config.validate().expect("the default budget carries 1080p");

        let frame = vec![0u8; config.frame_bytes()];
        let mut packetizer =
            scanline::Packetizer::new(1920, 1080, false, &frame, config.payload_budget).unwrap();
        let mut buf = vec![0u8; config.payload_budget];
        let mut packets = 0usize;
        while let Some(built) = packetizer.next_into(0, &mut buf).unwrap() {
            assert!(built.len <= config.payload_budget);
            packets += 1;
        }
        assert_eq!(packets, 4320, "1080 rows of four packets each");
    }

    #[test]
    fn what_cannot_be_sent_is_declined_by_name_before_anything_opens() {
        let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
        let dest = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5004);

        let err = SenderConfig::new(dest, format, 1920, 1080, Rational::new(0, 1)).unwrap_err();
        assert_eq!(err, ConfigError::InvalidFrameRate { num: 0, den: 1 });

        let err = SenderConfig::new(dest, format, 1921, 1080, Rational::new(60, 1)).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsupportedGeometry { width: 1921, .. }),
            "{err:?}"
        );

        let interlaced = format.with_scan(ScanMode::Interlaced);
        let err =
            SenderConfig::new(dest, interlaced, 1920, 1080, Rational::new(30, 1)).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsupportedScanForSender { .. }),
            "{err:?}"
        );

        let err = SenderConfig::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            format,
            1920,
            1080,
            Rational::new(60, 1),
        )
        .unwrap_err();
        assert_eq!(err, ConfigError::InactivePort { index: 0 });
    }

    #[test]
    fn a_budget_that_cannot_carry_the_geometry_is_declined_by_validate() {
        let err = config().with_payload_budget(4).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsupportedPayloadBudget { budget: 4, .. }),
            "{err:?}"
        );

        let err = config()
            .with_payload_budget(4000)
            .validate()
            .expect_err("a payload bigger than the buffer holding it");
        assert!(
            matches!(err, ConfigError::PayloadBudgetExceedsBuffer { .. }),
            "{err:?}"
        );

        let err = config().with_frame_buffers(2, 2).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidSendPool { .. }),
            "{err:?}"
        );
    }

    /// Distinct flows get distinct identities, and the same flow keeps
    /// its own across restarts — which is what makes an SSRC assertable.
    #[test]
    fn the_default_ssrc_is_a_function_of_the_destination() {
        let a = SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 1), 5004);
        let b = SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 2), 5004);
        let c = SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 1), 5006);
        assert_eq!(default_ssrc(a), default_ssrc(a));
        assert_ne!(default_ssrc(a), default_ssrc(b));
        assert_ne!(default_ssrc(a), default_ssrc(c));
    }
}
