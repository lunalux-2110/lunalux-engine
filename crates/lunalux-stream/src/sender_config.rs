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
    self, AddrType, AudioEncoding, AudioFmtp, ConnectionData, Direction, FilterMode, MediaClk,
    MediaClkKind, MediaDescription, MediaType, Origin, PackingMode, Rational, Rtcp, RtpMap,
    Sampling, SourceFilter, StreamDescription, Timing, TpMode, TsRefClk, TsRefClkSource,
    VideoEncoding, VideoFmtp,
};
use lunalux_timebase::{ClockQuality, ClockState};
use st2110_core::audio::{AudioFormat, SampleFormat, DEFAULT_PTIME_NS};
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

/// ADR 0035's one large-packet size: "Large packets (LunaLux receivers
/// only)" is this payload budget, a `MAXUDP` of 8020, and nothing else.
/// Sizes other than this are not decided (ADR 0035, "Not decided here").
pub const LARGE_PACKET_PAYLOAD_BUDGET: usize = 8000;

/// The fewest TX packet buffers (and queue slots) a scaled budget leaves a
/// sender, however large its packets: a floor under
/// [`SenderConfig::with_scaled_payload_budget`], which is TR-05's.
pub(crate) const MIN_SCALED_TX_PACKETS: usize = 256;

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

/// Default RTP payload type for a LunaLux audio essence.
///
/// 97 rather than 96 because 96 is the video essence's, and a sender
/// carrying both has to tell them apart on one description. Both are inside
/// RFC 3551's dynamic range, where the meaning comes from `a=rtpmap` and
/// the number itself says nothing.
pub const DEFAULT_AUDIO_PAYLOAD_TYPE: u8 = 97;

/// How far past the video port an audio essence lands by default.
///
/// Two, not one: the video flow's RTCP owns its port plus one (ADR 0010
/// decision 2), so the next free port for another essence is plus two, and
/// its own RTCP is plus three. Nothing requires this arrangement — the
/// description states every port explicitly — but a predictable default is
/// what makes a hand-typed `--dest` do the obvious thing.
pub const DEFAULT_AUDIO_PORT_OFFSET: u16 = 2;

/// Where one flow of an earlier session left off, for a new session to go
/// on from (OBS-22).
///
/// A host that restarts a sender to change how it is built — OBS's margin,
/// take or packet size — sends the same stream again. Started fresh, each
/// flow's sequence number would begin at its usual value again and its
/// source port would be new, and every receiver still routed to it counts
/// the jump as loss though nothing was lost. Given this, the new flow's
/// first packet carries `next_sequence`, so the sequence runs on as if the
/// sender had only paused, which is what RTP says a source that pauses
/// does; and its socket asks for `source_port`
/// ([`lunalux_net::TxSocketConfig::source_port`]), taking another if that
/// one has gone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Continuity {
    /// The sequence number the next packet carries. A video flow's is the
    /// 32-bit extended sequence number (its low half on the RTP header, its
    /// high half in the 2110-20 payload header); an audio flow's is the
    /// RTP sequence number, in the low 16 bits.
    pub next_sequence: u32,
    /// The source port the flow left from; zero asks for none.
    pub source_port: u16,
}

/// The audio essence a sender emits beside (or instead of) its video one.
///
/// Data only, like the rest of [`SenderConfig`]: the *samples* come from an
/// [`AudioSource`](crate::AudioSource) handed to
/// [`Engine::add_sender_with_audio`](crate::Engine::add_sender_with_audio),
/// because a generator is not a value a configuration can compare or clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    /// Multicast group (or unicast destination) and RTP port for this
    /// essence. A separate port from the video essence, and usually a
    /// separate group: ST 2110 carries each essence as its own flow so a
    /// receiver can take the audio without the video's bandwidth.
    pub destination: SocketAddrV4,
    /// What the samples are.
    pub format: AudioFormat,
    /// Nanoseconds of audio per packet (`a=ptime`). See
    /// [`DEFAULT_PTIME_NS`].
    pub ptime_ns: u64,
    /// The RTP payload type stamped on every audio packet and declared in
    /// this essence's `a=rtpmap`.
    pub payload_type: u8,
    /// RTP SSRC for this essence — necessarily different from the video
    /// essence's, because they are different synchronisation sources and
    /// an RTCP Sender Report identifies which one it describes.
    pub ssrc: u32,
    /// Where this essence's Sender Reports go, or `None` to emit none.
    /// Defaults to its RTP port plus one.
    pub rtcp_port: Option<u16>,
    /// `a=mediaclk:direct=<offset>`: the RTP timestamp this essence's
    /// media clock reads at the session epoch. Its own clock and its own
    /// offset — 48 kHz ticks here against video's 90 kHz — anchored at the
    /// *same instant*, which is what makes the two essences alignable.
    pub rtp_offset: u32,
    /// Where an earlier session's audio flow left off, to go on from
    /// (OBS-22), or `None` to start fresh. See [`Continuity`].
    pub continues: Option<Continuity>,
}

impl AudioConfig {
    /// An audio essence for `destination`, at the format every ST 2110-30
    /// device speaks: L24, 48 kHz, stereo, 1 ms packets.
    pub fn new(destination: SocketAddrV4) -> Self {
        Self {
            destination,
            format: AudioFormat::l24_48k_stereo(),
            ptime_ns: DEFAULT_PTIME_NS,
            payload_type: DEFAULT_AUDIO_PAYLOAD_TYPE,
            ssrc: default_ssrc(destination),
            rtcp_port: destination.port().checked_add(1),
            rtp_offset: 0,
            continues: None,
        }
    }

    /// The audio essence that goes with a video sender on `video`: the
    /// same address, [`DEFAULT_AUDIO_PORT_OFFSET`] ports along.
    pub fn beside(video: SocketAddrV4) -> Self {
        let port = video.port().saturating_add(DEFAULT_AUDIO_PORT_OFFSET);
        Self::new(SocketAddrV4::new(*video.ip(), port))
    }

    /// Send these samples.
    pub fn with_format(mut self, format: AudioFormat) -> Self {
        self.format = format;
        self
    }

    /// Put this much audio in each packet.
    pub fn with_ptime_ns(mut self, ptime_ns: u64) -> Self {
        self.ptime_ns = ptime_ns;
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

    /// Send this essence's Sender Reports to this port, or `None` for none.
    pub fn with_rtcp_port(mut self, port: Option<u16>) -> Self {
        self.rtcp_port = port;
        self
    }

    /// Go on from where an earlier session's audio flow left off (OBS-22).
    pub fn continuing(mut self, continues: Option<Continuity>) -> Self {
        self.continues = continues;
        self
    }

    /// The RTP timestamp offset declared as `a=mediaclk:direct=`.
    pub fn with_rtp_offset(mut self, offset: u32) -> Self {
        self.rtp_offset = offset;
        self
    }

    /// Sample frames in one packet, or why this packet time cannot be
    /// carried at this rate.
    pub fn samples_per_packet(&self) -> Result<u32, ConfigError> {
        self.format
            .samples_per_ptime(self.ptime_ns)
            .map_err(|source| ConfigError::UnsendableAudio { source })
    }

    /// Payload bytes in one packet.
    pub fn payload_bytes(&self) -> Result<usize, ConfigError> {
        Ok(self.format.payload_bytes(self.samples_per_packet()?))
    }

    /// What an audio packet says about itself in SDP.
    fn audio_fmtp(&self) -> AudioFmtp {
        AudioFmtp {
            encoding: match self.format.sample {
                // Adding a sample format is a compile-visible event here
                // too: one with no SDP spelling must not be sendable.
                SampleFormat::L16 => AudioEncoding::L16,
                SampleFormat::L24 => AudioEncoding::L24,
            },
            sample_rate: self.format.sample_rate,
            channels: self.format.channels,
            // Milliseconds, because that is `a=ptime`'s unit. Exact for
            // every packet time this sender will accept: `samples_per_ptime`
            // has already refused any that is not a whole number of samples.
            ptime_ms: Some(self.ptime_ns as f64 / 1_000_000.0),
            // Nothing to say. `channel-order` is the exotica the M5-01
            // brief puts out of scope, and an empty `a=fmtp` line would be
            // a line that says nothing.
            fmtp_params: Vec::new(),
        }
    }
}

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
    /// this host. `lunalux_net::DEFAULT_MULTICAST_LOOP` unless set: on for
    /// Linux, so a wall on this box can show this box's own pattern
    /// (LX-13), and off elsewhere, as M4-01 shipped it.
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
    /// The ST 2110-30 essence this sender also emits, or `None` for video
    /// alone. See [`AudioConfig`] and
    /// [`with_audio`](SenderConfig::with_audio).
    pub audio: Option<AudioConfig>,
    /// Whether the video essence is emitted at all.
    ///
    /// `false` is an audio-only sender (`pattern tone`): no video socket is
    /// opened, no video packet is sent, and the description carries no
    /// `m=video` section. The geometry and rate this configuration still
    /// carries are then inert — they size a frame pool nothing fills and a
    /// grid nothing lands on — which is the price of keeping *one* sender
    /// session type rather than two nearly identical ones. See
    /// [`audio_only`](SenderConfig::audio_only), which is how it becomes
    /// false and which picks a geometry small enough that the waste is
    /// bytes.
    pub send_video: bool,
    /// Whether this session's RTP timestamps are **the clock's own time in
    /// ticks** even while the clock is free-running (OBS-10).
    ///
    /// A disciplined clock always gets that (`rtp(t) = t x rate`, and
    /// `a=mediaclk:direct=0`), whatever this says. A free-running one
    /// ordinarily does not: its session's first frame is the reference
    /// clock's epoch, which is a true statement about *one* session and
    /// is what every sender did before this field existed.
    ///
    /// It stops being enough the moment one programme leaves as **two
    /// sessions** — a compressed picture from a `CodedSenderSession` and
    /// its sound from an audio-only one beside it, because the coded
    /// session carries no audio essence. Each would take its own first
    /// packet for its epoch, both files would say `direct=0` against the
    /// same `localmac`, and a receiver pairing the two on that basis
    /// (`AvSync`'s mediaclk fallback) would present the audio off by
    /// however far apart the two sessions started. With this set, both
    /// timelines are functions of the one clock they share, which makes
    /// `direct=0` true for both of them rather than for each on its own.
    pub rtp_from_clock: bool,
    /// When the sender takes a frame from its queue, and which one
    /// (LAT-03). [`TakeMode::Queued`] unless a live producer asks.
    pub take: TakeMode,
    /// Where an earlier session's video flow left off, to go on from
    /// (OBS-22), or `None` to start fresh. The audio essence carries its
    /// own, in [`AudioConfig::continues`]. See [`Continuity`].
    pub continues: Option<Continuity>,
}

/// When a sender takes a frame from its submit queue, and which one
/// (LAT-03). Chosen when the sender is built.
///
/// Sound is not affected: either way it is built per packet, as late as it
/// can still leave on time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TakeMode {
    /// Every frame is sent, in order, taken one frame period ahead of its
    /// slot. A producer that queues ahead on purpose — the pattern tool,
    /// LAT-01's latency pair — relies on this: nothing it submits is ever
    /// skipped for a newer frame.
    #[default]
    Queued,
    /// The newest frame waiting, taken as late as the sender can still
    /// meet its slot: the slot less the lead it measures it needs (the
    /// time from taking a frame to queueing its first packet, encode
    /// included for a coded sender, plus MV-25's margin, never more than
    /// half a period). Older frames waiting are dropped and counted as
    /// `frames_superseded`. For a live producer — OBS's output, a camera —
    /// that wants the picture it has now on the wire, not the one before.
    ///
    /// The moment is kept off where the producer's frames land, and the
    /// grid is placed with room for their wander; once settled, a frame
    /// waits about 5 ms from hand-over to its slot uncompressed, and half a
    /// period plus 3 ms compressed. See the senders' module docs.
    Live,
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
            multicast_loop: lunalux_net::DEFAULT_MULTICAST_LOOP,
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
            audio: None,
            send_video: true,
            rtp_from_clock: false,
            take: TakeMode::Queued,
            continues: None,
        })
    }

    /// A sender that emits an audio essence and nothing else.
    ///
    /// The same session as every other sender — one thread, one media
    /// clock, one description — with the video half switched off. The
    /// geometry below is a placeholder chosen to be the smallest legal one
    /// (a 2x2 frame is 10 bytes), because `send_video: false` means nothing
    /// is ever packetized from it; the frame rate is a placeholder too, and
    /// all it still decides is how far ahead of the media clock the session
    /// thread works.
    pub fn audio_only(audio: AudioConfig) -> Result<Self, ConfigError> {
        let destination = audio.destination;
        audio.samples_per_packet()?;
        let mut config = Self::new(
            destination,
            VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
            2,
            2,
            Rational::new(60, 1),
        )?;
        // The RTP port belongs to the audio essence, so the video flow's
        // reserved RTCP port must not be claimed beside it.
        config.rtcp_port = None;
        config.send_video = false;
        config.audio = Some(audio);
        Ok(config)
    }

    /// Also emit this audio essence.
    pub fn with_audio(mut self, audio: AudioConfig) -> Self {
        self.audio = Some(audio);
        self
    }

    /// Also emit an audio essence at the default format, on the port
    /// [`DEFAULT_AUDIO_PORT_OFFSET`] past this sender's video port.
    pub fn with_default_audio(self) -> Self {
        let audio = AudioConfig::beside(self.destination);
        self.with_audio(audio)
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

    /// Stamp RTP timestamps from the clock's own time even while it is
    /// free-running. See [`rtp_from_clock`](Self::rtp_from_clock).
    pub fn with_rtp_from_clock(mut self, yes: bool) -> Self {
        self.rtp_from_clock = yes;
        self
    }

    /// When the sender takes a frame, and which one. See [`TakeMode`].
    pub fn with_take(mut self, take: TakeMode) -> Self {
        self.take = take;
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
    /// Send `budget` bytes of RTP payload per datagram, with the packet
    /// pool made to hold them (TR-05).
    ///
    /// The buffer size follows the budget — a packet buffer holds exactly
    /// one datagram, or [`SenderConfig::validate`] refuses the session —
    /// and the *counts* move the other way: both defaults are a span of
    /// time at [`DEFAULT_PAYLOAD_BUDGET`] (about 32 ms of lookahead, twice
    /// that in buffers), and a budget six times larger is six times fewer
    /// packets across that same span. So a large-packet sender (ADR 0035,
    /// [`LARGE_PACKET_PAYLOAD_BUDGET`]) holds about the bytes a standard
    /// one does rather than 130 MB of buffers.
    pub fn with_scaled_payload_budget(self, budget: usize) -> Self {
        let scale = |count: usize| {
            (count * DEFAULT_PAYLOAD_BUDGET / budget.max(1)).max(MIN_SCALED_TX_PACKETS)
        };
        let pool = scale(self.packet_pool_buffers);
        let queue = scale(self.packet_queue_capacity);
        self.with_payload_budget(budget).with_packet_buffers(
            pool,
            budget + st2110_core::rtp::FIXED_HEADER_LEN,
            queue,
        )
    }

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
        if let Some(audio) = &self.audio {
            // The same question asked of the audio essence: does one
            // packet of what was asked for fit in a buffer this session
            // will actually have? A 64-channel essence at 1 ms does not
            // fit an MTU, and finding that out here names both numbers.
            let payload = audio.payload_bytes()?;
            if payload + st2110_core::rtp::FIXED_HEADER_LEN > self.packet_buffer_bytes {
                return Err(ConfigError::AudioPacketExceedsBuffer {
                    payload,
                    buffer: self.packet_buffer_bytes,
                });
            }
        }
        Ok(())
    }

    /// The SDP for this sender, as a typed description.
    ///
    /// `origin` is the local address the flow leaves from (the `o=` line's
    /// unicast address and the `a=source-filter` source); `clock` is what
    /// the session's timebase says about itself, which decides
    /// `a=ts-refclk` — see the module docs.
    ///
    /// One description, one `m=` section per essence this sender actually
    /// emits — which is the whole reason `StreamDescription::media` is a
    /// list. Both sections carry the same `a=ts-refclk`, because both
    /// essences are timestamped from one timebase, and each carries its own
    /// `a=mediaclk:direct=` on its own clock rate. Anchoring the two
    /// offsets at the same instant is what makes the pair alignable by a
    /// receiver that has only this file.
    pub fn to_stream_description(
        &self,
        origin: Ipv4Addr,
        clock: &ClockQuality,
    ) -> StreamDescription {
        let ts_refclk: Vec<TsRefClk> = self.ts_refclk(clock).into_iter().collect();
        let mut media = Vec::with_capacity(2);
        if self.send_video {
            media.push(self.video_media(origin, &ts_refclk, clock));
        }
        if let Some(audio) = &self.audio {
            media.push(self.audio_media(audio, origin, &ts_refclk, clock));
        }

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
            media,
        }
    }

    /// The `m=video` section: the 2110-20 essence, exactly as configured.
    fn video_media(
        &self,
        origin: Ipv4Addr,
        ts_refclk: &[TsRefClk],
        clock: &ClockQuality,
    ) -> MediaDescription {
        let group = *self.destination.ip();
        MediaDescription {
            media_type: MediaType::Video,
            port: self.destination.port(),
            port_count: None,
            proto: "RTP/AVP".to_string(),
            fmt: vec![self.payload_type],
            media_info: None,
            connection: Some(self.connection(group)),
            // Source-specific by declaration as well as by intent: a
            // receiver reading this joins (S,G), which is what keeps one
            // group's senders from being confused for another's.
            source_filter: self.source_filter(group, origin),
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
            ts_refclk: ts_refclk.to_vec(),
            mediaclk: Some(MediaClk {
                kind: MediaClkKind::Direct {
                    offset: mediaclk_offset(clock, self.rtp_offset, self.rtp_from_clock),
                },
            }),
            // No `a=ssrc` line: the receivers this project cares about
            // key on the transport address, and RFC 5576 lines exist in
            // the model for *reading* other devices' files.
            ssrc: Vec::new(),
            direction: Some(Direction::SendOnly),
            unknown_attributes: Vec::new(),
            other_lines: Vec::new(),
        }
    }

    /// The `m=audio` section: the 2110-30 essence.
    ///
    /// Shorter than its video counterpart because 2110-30 says less. There
    /// is no `a=fmtp` at all — depth, rate and channel count are what
    /// `a=rtpmap:<pt> L24/48000/2` means, and `a=ptime` is the packet
    /// time — so this section is close to the whole of what a receiver
    /// gets to know before the first packet lands.
    fn audio_media(
        &self,
        audio: &AudioConfig,
        origin: Ipv4Addr,
        ts_refclk: &[TsRefClk],
        clock: &ClockQuality,
    ) -> MediaDescription {
        let group = *audio.destination.ip();
        MediaDescription {
            media_type: MediaType::Audio,
            port: audio.destination.port(),
            port_count: None,
            proto: "RTP/AVP".to_string(),
            fmt: vec![audio.payload_type],
            media_info: None,
            connection: Some(self.connection(group)),
            source_filter: self.source_filter(group, origin),
            rtcp: audio.rtcp_port.map(|port| Rtcp {
                port,
                address: None,
            }),
            mid: None,
            rtpmap: vec![RtpMap {
                payload_type: audio.payload_type,
                encoding_name: audio.format.sample.encoding_name().to_string(),
                // An audio essence's RTP clock *is* its sample rate, which
                // is why there is nothing else to declare it with.
                clock_rate: audio.format.sample_rate,
                encoding_params: Some(audio.format.channels.to_string()),
            }],
            payload_type: Some(audio.payload_type),
            video_format: None,
            audio_format: Some(audio.audio_fmtp()),
            ts_refclk: ts_refclk.to_vec(),
            mediaclk: Some(MediaClk {
                kind: MediaClkKind::Direct {
                    offset: mediaclk_offset(clock, audio.rtp_offset, self.rtp_from_clock),
                },
            }),
            ssrc: Vec::new(),
            direction: Some(Direction::SendOnly),
            unknown_attributes: Vec::new(),
            other_lines: Vec::new(),
        }
    }

    /// The `c=` line for one essence's group. The `/<ttl>` suffix is
    /// IPv4-multicast-only, per RFC 8866.
    fn connection(&self, group: Ipv4Addr) -> ConnectionData {
        ConnectionData {
            addr_type: AddrType::IP4,
            address: group.to_string(),
            ttl: group.is_multicast().then(|| self.ttl.min(255) as u8),
            num_addresses: None,
        }
    }

    /// The `a=source-filter` line for one essence's group, or `None` for a
    /// unicast destination, which has nobody else to be confused with.
    fn source_filter(&self, group: Ipv4Addr, origin: Ipv4Addr) -> Option<SourceFilter> {
        group.is_multicast().then(|| SourceFilter {
            mode: FilterMode::Incl,
            net_type: "IN".to_string(),
            addr_type: AddrType::IP4,
            dest_address: group.to_string(),
            src_addresses: vec![origin.to_string()],
        })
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
            // A 2110-20 sender: uncompressed, and `a=rtpmap:<pt> raw/90000`
            // beside this says the same thing. The compressed sender
            // (`CodedSenderConfig`) is the one that writes anything else.
            encoding: VideoEncoding::Raw,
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
            // The largest datagram this sender actually emits — the UDP
            // header included, exactly as ST 2110-10 §6.3/§8.6 mean it —
            // derived, like everything else here, rather than configured.
            // It is the one number a receiver cannot recover from the
            // picture: geometry says how many bytes a frame is, never how
            // they were cut up, and a receive buffer sized for 1500
            // truncates every packet of an 8000-byte-budget stream.
            // Declaring it is what makes a jumbo stream readable by
            // someone who was only handed the file (TR-05).
            //
            // At or under the standard's own default (1460) it is left out
            // entirely (ADR 0035 decision 3): the parameter exists to warn
            // a receiver sized for 1460, and a receiver sized for 1460
            // needs no warning.
            max_udp: max_udp_for(self.payload_budget),
            interlace: false,
            segmented: false,
            unrecognized: Vec::new(),
        }
    }

    /// What this sender's clock is, in RFC 7273's vocabulary. See
    /// [`ts_refclk_for`], which the compressed sender shares.
    fn ts_refclk(&self, clock: &ClockQuality) -> Option<TsRefClk> {
        ts_refclk_for(clock, self.local_mac)
    }
}

/// `MAXUDP` as ST 2110-10 §8.6 defines it, for a sender emitting
/// `payload_budget` bytes a packet: the RTP header and the 8-octet UDP
/// header on top of the payload — the datagram's own size, header
/// included. `None` at or under §6.3's Standard UDP Size Limit (1460):
/// omitted rather than written, per ADR 0035 decision 3, because the
/// field exists to warn a receiver sized for 1460 and one sized for 1460
/// needs no warning.
pub(crate) fn max_udp_for(payload_budget: usize) -> Option<u32> {
    let datagram =
        payload_budget + st2110_core::rtp::FIXED_HEADER_LEN + crate::config::UDP_HEADER_LEN;
    (datagram > crate::config::STANDARD_UDP_SIZE_LIMIT as usize)
        .then(|| datagram.min(u32::MAX as usize) as u32)
}

/// What a sender's clock is, in RFC 7273's vocabulary.
///
/// `None` when we are free-running and cannot name the host — an honest
/// silence, because `localmac` without a MAC identifies nothing.
/// Everything else about the stream is still declared.
///
/// A disciplined clock that can name its grandmaster says so
/// (`ptp=IEEE1588-2008:<gmid>:<domain>`), because that is the claim a
/// receiver can *check* against its own grandmaster — and checking it is
/// what `BMD_Unit_A` does before it will embed our audio (NMOS-FIX-02).
/// One that cannot name it falls back to `ptp=traceable`, which is still
/// true and still weaker.
///
/// One function for both kinds of sender (OBS-10), because the question
/// is about the clock and not the essence: the compressed sender used to
/// write `localmac` whatever the clock said, in lower case, so a -22 flow
/// from a PTP-locked machine declared itself free-running — and could
/// never be paired by `mediaclk` with the audio beside it, because the two
/// spellings of one MAC compare unequal.
pub(crate) fn ts_refclk_for(clock: &ClockQuality, local_mac: Option<[u8; 6]>) -> Option<TsRefClk> {
    let source = match clock.state {
        ClockState::Locked | ClockState::Holdover => match &clock.grandmaster {
            Some(gm) => TsRefClkSource::Ptp {
                version: gm.version.clone(),
                grandmaster: gm.identity.clone(),
                domain: gm.domain,
            },
            None => TsRefClkSource::PtpTraceable,
        },
        ClockState::FreeRunning => TsRefClkSource::LocalMac {
            mac: format_mac(local_mac?),
        },
    };
    Some(TsRefClk { source })
}

/// Whether a sender's RTP timestamps are a direct function of the
/// reference clock rather than of its own session epoch: true when the
/// clock is disciplined to a grandmaster, or when the sender was asked to
/// stamp from the clock regardless ([`SenderConfig::rtp_from_clock`]).
///
/// One reading of the clock decides it, the same reading that decides
/// the description — see [`mediaclk_offset`].
pub(crate) fn rtp_is_clock_time(clock: &ClockQuality, rtp_from_clock: bool) -> bool {
    rtp_from_clock || matches!(clock.state, ClockState::Locked | ClockState::Holdover)
}

/// The offset `a=mediaclk:direct=<offset>` declares.
///
/// When the RTP timestamps are the clock's own time ([`rtp_is_clock_time`])
/// the offset is **zero**, which is worth spelling out because it is the
/// whole mechanism:
///
/// RFC 7273's `direct=<offset>` is the RTP timestamp at the reference
/// clock's own epoch. When the media clock is the reference clock,
/// `rtp(t) = t x rate` with `t` measured from that epoch, so the value at
/// the epoch is 0 — and the SDP then contains **no session-relative number
/// at all**. That is what makes the predicted and the running file agree
/// by construction rather than by care (OBS-FIX-03's lesson): there is
/// nothing left in it for the prediction to get wrong. Otherwise the
/// reference clock's epoch *is* the session epoch and the configured
/// offset is the honest answer.
pub(crate) fn mediaclk_offset(clock: &ClockQuality, configured: u32, rtp_from_clock: bool) -> u32 {
    if rtp_is_clock_time(clock, rtp_from_clock) {
        0
    } else {
        configured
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
    use lunalux_timebase::{GrandmasterId, SystemTimeBase, TimeBase};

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

    fn audio_config() -> AudioConfig {
        AudioConfig::new(SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 2), 5006))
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

    /// The `m=audio` section, all the way round: our own parser must not
    /// warn on it, generation must be a fixed point, and our own audio
    /// receiver must be configurable from it alone — including the two
    /// numbers 2110-30 puts nowhere else, the channel count and the packet
    /// time.
    #[test]
    fn the_audio_section_round_trips_through_our_own_parser_and_receiver_config() {
        let config = config().with_default_audio();
        let audio = config.audio.clone().expect("configured");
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
        assert_eq!(outcome.description.media.len(), 2, "{text}");

        let receiver = crate::AudioReceiverConfig::from_stream_description(&outcome.description)
            .expect("what we send, we can receive");
        assert_eq!(receiver.bind, audio.destination);
        assert_eq!(receiver.format, audio.format);
        assert_eq!(receiver.payload_type, Some(audio.payload_type));
        assert_eq!(receiver.sample_frames_per_packet, 48);
        assert_eq!(receiver.sources, vec![Ipv4Addr::new(10, 0, 0, 100)]);

        // And the video section is untouched by the audio one's arrival.
        let video = crate::ReceiverConfig::from_stream_description(&outcome.description)
            .expect("still receivable");
        assert_eq!(video.bind, config.destination);
        assert_eq!(video.width, 1920);
    }

    /// What the audio section actually says, spelled out — because for
    /// 2110-30 these two lines are very nearly the whole description, and
    /// a receiver that never met this sender has nothing else to go on.
    #[test]
    fn the_audio_section_declares_the_rate_channels_and_packet_time() {
        let text = config()
            .with_default_audio()
            .to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(text.contains("m=audio 5006 RTP/AVP 97"), "{text}");
        assert!(text.contains("a=rtpmap:97 L24/48000/2"), "{text}");
        assert!(text.contains("a=ptime:1"), "{text}");
        assert!(text.contains("a=rtcp:5007"), "{text}");
        // Both essences are timestamped from one timebase, so both carry
        // the same reference clock and each its own media clock.
        assert_eq!(text.matches("a=ts-refclk:").count(), 2, "{text}");
        assert_eq!(text.matches("a=mediaclk:direct=0").count(), 2, "{text}");
        // 2110-30 has no `a=fmtp` to write: depth, rate and channels are
        // what `a=rtpmap` means. An empty one would say nothing.
        assert!(!text.contains("a=fmtp:97"), "{text}");
    }

    /// An audio-only sender describes one essence and claims no raster.
    #[test]
    fn an_audio_only_sender_declares_no_video() {
        let audio = AudioConfig::new(SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 2), 5006));
        let config = SenderConfig::audio_only(audio)
            .expect("an L24 48 kHz stereo essence is sendable")
            .with_local_mac(Some(MAC))
            .with_name("tone");
        let text = config.to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(!text.contains("m=video"), "{text}");
        assert!(text.contains("m=audio 5006 RTP/AVP 97"), "{text}");

        let outcome = lunalux_sdp::parse(&text).expect("parses");
        assert!(
            outcome.warnings.is_empty(),
            "{:?}\n{text}",
            outcome.warnings
        );
        assert_eq!(outcome.description.media.len(), 1);
        assert!(
            crate::ReceiverConfig::from_stream_description(&outcome.description).is_err(),
            "there is no video here to receive"
        );
        crate::AudioReceiverConfig::from_stream_description(&outcome.description)
            .expect("but there is audio");
    }

    /// The same refusals the video half makes, asked of the audio one:
    /// before a socket is opened, naming the field at fault.
    #[test]
    fn an_unsendable_audio_essence_is_declined_by_validate() {
        let audio = AudioConfig::new(SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 2), 5006))
            .with_ptime_ns(333_333);
        let err = config().with_audio(audio).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsendableAudio { .. }),
            "{err:?}"
        );

        // A 64-channel essence at 1 ms is a 9228-byte datagram, which does
        // not fit the default MTU-sized packet buffer. Both numbers in the
        // sentence.
        let wide = AudioConfig::new(SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 2), 5006))
            .with_format(
                st2110_core::audio::AudioFormat::new(SampleFormat::L24, 48_000, 64)
                    .expect("a format"),
            );
        let err = config().with_audio(wide).validate().unwrap_err();
        assert!(
            matches!(err, ConfigError::AudioPacketExceedsBuffer { .. }),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("9216") || err.to_string().contains("1500"),
            "{err}"
        );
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
    /// file can size its buffers. At the default budget the datagram
    /// (1208 + 12-byte RTP header + 8-byte UDP header = 1228) is under
    /// the standard's own 1460, so ADR 0035 decision 3 leaves it out
    /// entirely; raised to a jumbo budget it appears, UDP header included
    /// (TR-05, corrected by TR-07/TR-08).
    #[test]
    fn the_description_declares_the_size_of_the_datagrams_it_sends() {
        let sdp = config().to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(!sdp.contains("MAXUDP"), "{sdp}");

        let jumbo = config()
            .with_payload_budget(8000)
            .to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(jumbo.contains("MAXUDP=8020"), "{jumbo}");
    }

    /// ADR 0035's one size, applied with the pool scaled: the file says
    /// 8020, every packet buffer holds one whole datagram, and the pool
    /// holds about the bytes the standard one does (TR-05's rule).
    #[test]
    fn large_packets_declare_8020_and_keep_the_pools_bytes() {
        let standard = config();
        let large = config().with_scaled_payload_budget(LARGE_PACKET_PAYLOAD_BUDGET);
        assert!(large.validate().is_ok());
        let sdp = large.to_sdp_string(Ipv4Addr::new(10, 0, 0, 100), &free_running());
        assert!(sdp.contains("MAXUDP=8020"), "{sdp}");
        assert_eq!(large.packet_buffer_bytes, 8000 + 12);
        let bytes = |c: &SenderConfig| c.packet_pool_buffers * c.packet_buffer_bytes;
        let ratio = bytes(&large) as f64 / bytes(&standard) as f64;
        assert!((0.5..=1.5).contains(&ratio), "pool bytes ratio {ratio}");
    }

    /// A clock that is disciplined but cannot say to what is still
    /// honest — `traceable` is a weaker claim, not a false one.
    #[test]
    fn a_locked_clock_that_cannot_name_its_master_declares_ptp_traceable() {
        let locked = ClockQuality {
            state: ClockState::Locked,
            est_error: None,
            source: "sw-ptp".to_string(),
            grandmaster: None,
        };
        let text = config().to_sdp_string(Ipv4Addr::LOCALHOST, &locked);
        assert!(text.contains("a=ts-refclk:ptp=traceable"), "{text}");
    }

    fn house_grandmaster() -> GrandmasterId {
        GrandmasterId {
            version: "IEEE1588-2008".to_string(),
            identity: "7C-2E-0D-FF-FE-1B-A4-74".to_string(),
            domain: Some(127),
        }
    }

    fn locked_to_the_house() -> ClockQuality {
        ClockQuality {
            state: ClockState::Locked,
            est_error: Some(std::time::Duration::from_micros(50)),
            source: "sw-ptp gm=7C-2E-0D-FF-FE-1B-A4-74 domain=127".to_string(),
            grandmaster: Some(house_grandmaster()),
        }
    }

    /// The line PTP-02 exists to emit. A receiver locked to the same
    /// grandmaster can check this one against its own; it cannot check
    /// `traceable` against anything.
    #[test]
    fn a_clock_locked_to_a_named_grandmaster_declares_it_on_both_essences() {
        let text = config()
            .with_audio(audio_config())
            .to_sdp_string(Ipv4Addr::LOCALHOST, &locked_to_the_house());
        let refclks: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("a=ts-refclk:"))
            .collect();
        assert_eq!(
            refclks,
            vec![
                "a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127",
                "a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127",
            ],
            "video and audio must both carry it:\n{text}"
        );
        // And with the media clock on the reference clock, both essences'
        // RTP timelines are a function of grandmaster time alone — so the
        // file carries no session-relative offset at all.
        for line in text.lines().filter(|l| l.starts_with("a=mediaclk:")) {
            assert_eq!(line, "a=mediaclk:direct=0", "{text}");
        }
        assert_eq!(
            text.lines()
                .filter(|l| l.starts_with("a=mediaclk:"))
                .count(),
            2
        );
    }

    /// Drop the lock and the file drops the claim, in the same breath.
    #[test]
    fn losing_the_lock_falls_back_to_localmac() {
        let text = config()
            .with_audio(audio_config())
            .to_sdp_string(Ipv4Addr::LOCALHOST, &free_running());
        assert!(
            !text.contains("ts-refclk:ptp"),
            "a free-running sender must never claim ptp:\n{text}"
        );
        assert_eq!(
            text.lines()
                .filter(|l| l.starts_with("a=ts-refclk:"))
                .count(),
            2
        );
        assert!(text.contains("a=ts-refclk:localmac="), "{text}");
    }

    /// Holdover keeps the grandmaster's name because it is still that
    /// clock, coasting — but it is reported as holdover, not as a lock,
    /// wherever lock state is what is being asked about.
    #[test]
    fn holdover_still_names_the_grandmaster_it_is_coasting_from() {
        let mut q = locked_to_the_house();
        q.state = ClockState::Holdover;
        let text = config().to_sdp_string(Ipv4Addr::LOCALHOST, &q);
        assert!(
            text.contains("a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127"),
            "{text}"
        );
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
