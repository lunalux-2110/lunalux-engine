//! Configuring the compressed sender and receiver.
//!
//! ST 2110-22's carriage, in two configs. Neither knows what codec it is
//! carrying — that is the point of ADR 0026 decision 1 — so the only thing
//! either says about the essence is the SDP media subtype it answers to,
//! which is what a [`CodecRegistry`](lunalux_codec_host::CodecRegistry)
//! resolves into a plugin.
//!
//! The configurations reuse [`SenderConfig`]'s vocabulary deliberately: a
//! compressed sender is an ordinary 2110 sender with one difference, and
//! the difference is where the packets come from. Destination, interface,
//! TTL, payload type, SSRC, the media clock and the pacer's grid are all
//! exactly what they were.

use std::net::SocketAddrV4;

use lunalux_codec_host::{Chroma, CodecConfig, Depth};
use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::{
    self, AddrType, ConnectionData, Direction, FilterMode, MediaClk, MediaClkKind,
    MediaDescription, MediaType, Origin, Rational, RtpMap, Sampling, SourceFilter,
    StreamDescription, Timing, TpMode, TsRefClk, VideoEncoding, VideoFmtp,
};
use lunalux_timebase::ClockQuality;
use st2110_core::coded::{self, MAX_CODED_UNIT_BYTES};
use st2110_core::format::{PixelFormat, VideoFormat};
use st2110_core::planar::PlanarChroma;

use crate::error::{ConfigError, StreamError};
use crate::sender_config::{
    DEFAULT_PAYLOAD_BUDGET, DEFAULT_SEND_POOL_FRAMES, DEFAULT_SEND_QUEUE_CAPACITY,
};

/// The SMPTE standard number a compressed essence declares.
pub const CODED_SMPTE_STANDARD_NUMBER: &str = "ST2110-22:2019";

/// What shape of frames a producer hands a compressed sender.
///
/// **Ruling 8 has two honest answers and this is which one applies.** A
/// producer whose pixels are ST 2110-20 wire bytes submits a packed
/// `FrameBuf`, and the session unpacks it into planar samples once per
/// frame before `encode_begin` — that is every producer this engine had
/// before MV-02, and the pass is timed and reported on its own. A producer
/// whose pixels are planar already (a GPU compositor, screen capture)
/// submits the planes, and nothing converts anywhere.
///
/// The two are not a mode switch on one queue: a sender is one or the
/// other for its whole life, because the pool it allocates and the frames
/// it hands out are different shapes. [`ProducerFrames::Packed`] is the
/// default, so every existing caller keeps the behaviour it had — ADR
/// 0025's "a CPU producer is completely unaffected" rule, restated for the
/// producer entry this adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProducerFrames {
    /// Packed RFC 4175 pgroups, unpacked by the session (ruling 8).
    Packed,
    /// Planar full-range 16-bit samples the producer wrote itself, in this
    /// chroma structure.
    ///
    /// The chroma is the *frame's*, never the codec's — ruling 1 again —
    /// and it is what decides whether platform surfaces are usable: they
    /// are exactly when this equals [`CodedSenderConfig::chroma`]. MV-02
    /// composes 4:4:4 against a codec configured 4:4:4, which is the first
    /// configuration in this engine where they agree.
    Planar { chroma: Chroma },
    /// Planar samples a producer writes **on the GPU**, in this chroma
    /// structure (LX-11).
    ///
    /// [`ProducerFrames::Planar`] with one more promise: nothing writes
    /// these planes from the CPU. On macOS that changes nothing — an
    /// `IOSurface` is memory both processors address. On Linux it is what
    /// allows a **dma-buf**, which the CPU cannot map: a CPU producer (the
    /// OBS output) handed one would write every frame through a staging
    /// copy, so only a producer that says this gets them, and then only
    /// when the codec takes GPU frames and its chroma is the frame's. The
    /// wall's compositor is that producer.
    GpuPlanar { chroma: Chroma },
}

/// What shape of frames a compressed receiver hands its consumer (LX-09).
///
/// The receive-side mirror of [`ProducerFrames`], and ruling 8 again from
/// the other end. [`ConsumerFrames::Packed`] is what every consumer had
/// before LX-09: the decoder writes planar samples into host memory and
/// the session packs them into ST 2110-20 pgroups, because everything
/// downstream of a [`crate::VideoFrame`] speaks wire bytes. On a discrete
/// GPU that is two trips across PCIe and a CPU pass per frame — the
/// bench measured 6.6 ms of pack alone on the-brain — for a consumer
/// (a window, a wall) that puts the picture straight back on the GPU.
///
/// [`ConsumerFrames::Gpu`] is the other honest answer: the decoder writes
/// the codec's own planar samples into GPU-resident planes (dma-bufs on
/// Linux, `IOSurface`s on Darwin) and the consumer takes those, through
/// [`crate::CodedReceiver::gpu_frames`], as [`crate::GpuVideoFrame`]s.
/// Nothing is packed and nothing is copied back. The session refuses to
/// start in this mode — by name — when the platform cannot allocate such
/// planes or the plugin did not declare it takes them, so a consumer that
/// asked for it knows before the first frame which path it is on.
///
/// A receiver is one or the other for its whole life, as a sender is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsumerFrames {
    /// ST 2110-20 pgroups in a [`crate::VideoFrame`], packed by the session.
    #[default]
    Packed,
    /// The codec's planar samples, left on the GPU.
    Gpu,
}

/// The chroma structure a frame in `pixel` **actually is**.
///
/// Ruling 1 (`codec-plugin.md`): `frame.chroma` is what the bytes are,
/// never what the codec was configured to produce. This engine's frame
/// buffers are wire-native, and every pixel format it has is 4:2:2 — so
/// this function is the one place that answers the question, and it
/// answers it from the buffer's own format rather than from any codec
/// setting. When a second pixel format arrives, this match stops
/// compiling, which is the point of writing it this way.
pub fn frame_chroma(pixel: PixelFormat) -> Chroma {
    match pixel {
        PixelFormat::YCbCr422_10 => Chroma::Yuv422,
    }
}

/// The bit depth a frame in `pixel` actually carries.
pub fn frame_depth(pixel: PixelFormat) -> Depth {
    match pixel {
        PixelFormat::YCbCr422_10 => Depth::Ten,
    }
}

/// How `st2110-core`'s plane arithmetic spells a chroma structure the
/// codec ABI names.
///
/// `None` for 4:2:0, which nothing in this engine produces and ADR 0026
/// decision 4 rules out: it costs real chroma and buys nothing. A caller
/// that gets `None` has asked for a frame shape this engine cannot make,
/// and is refused by name rather than given a plane of the wrong size.
pub fn planar_chroma(chroma: Chroma) -> Option<PlanarChroma> {
    match chroma {
        Chroma::Yuv422 => Some(PlanarChroma::Yuv422),
        Chroma::Yuv444 => Some(PlanarChroma::Yuv444),
        Chroma::Yuv420 => None,
    }
}

/// Default bytes of scratch a receiver keeps for rebuilding one coded
/// unit.
///
/// C-01's worst measured coded block is 1592 bytes and a jumbo packet is
/// 8000, so 16 KiB is an order above anything observed while staying far
/// under [`MAX_CODED_UNIT_BYTES`]. It is allocated once per session and
/// never grown (packet-model.md rule 1), and a unit that exceeds it is
/// refused by name rather than truncated — the precedent being
/// frame-model.md's `MAX_DECLARED_PACKET_BUFFER_BYTES`: a number that
/// arrives from the network sizes an allocation only within a ceiling we
/// chose.
pub const DEFAULT_MAX_CODED_UNIT_BYTES: usize = 16 * 1024;

/// What a compressed sender is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedSenderConfig {
    /// A name for logs, and the SDP session name (`s=`).
    pub name: String,
    pub destination: SocketAddrV4,
    pub interface: InterfaceSelector,
    pub ttl: u32,
    pub multicast_loop: bool,
    pub payload_type: u8,
    pub ssrc: u32,
    /// The SDP media subtype this stream declares — `"pyrowave"` for
    /// `video/pyrowave`. It is also the key a receiver resolves a plugin
    /// by, which is why the sender declares it rather than naming a
    /// codec id: the wire carries a media type, not an implementation.
    pub media_subtype: String,
    /// The raster underneath the compression: what the frames a producer
    /// submits are, and what a decoder produces at the far end.
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub frame_rate: Rational,
    /// Total lines per frame, active plus blanking — the gapped departure
    /// model's denominator, unchanged from -20.
    pub total_lines: u32,
    /// What shape of frames a producer hands this sender, and therefore
    /// whether the session converts anything at all.
    ///
    /// Defaults to [`ProducerFrames::Packed`], which is what every
    /// producer before MV-02 submits and what keeps this field from
    /// changing any existing caller's behaviour.
    pub producer: ProducerFrames,
    /// What the codec is configured to produce, in chroma and depth.
    ///
    /// ADR 0026 decision 4 settles the value: **4:4:4, never 4:2:0.** The
    /// 4:2:2 wire format converts to 4:4:4 exactly — C-01 measured
    /// infinite PSNR both ways — and 4:2:0 costs real chroma for nothing.
    ///
    /// **This is not the chroma of the frames this sender hands over.**
    /// Ruling 1 makes those two different questions: a frame says what its
    /// bytes are ([`frame_chroma`], from [`Self::format`]), and this field
    /// says what the codec's bitstream carries. A codec is asked to accept
    /// the first and produce the second.
    pub chroma: Chroma,
    pub depth: Depth,
    /// Target bits per pixel × 1000. 400 is the 0.4 bpp C-01 measured a
    /// luma ramp going transparent at; 4000 is camera content's working
    /// figure. Zero asks the codec for its own default.
    pub bpp_x1000: u32,
    /// Bytes of RTP payload per datagram, the ST 2110-22 payload header
    /// included.
    pub payload_budget: usize,
    pub rtp_offset: u32,
    pub sdp_version: u64,
    pub local_mac: Option<[u8; 6]>,
    pub frame_pool_frames: usize,
    pub frame_queue_capacity: usize,
    pub packet_pool_buffers: usize,
    pub packet_buffer_bytes: usize,
    pub packet_queue_capacity: usize,
    pub burst_period_ns: Option<u64>,
    /// Whether the RTP timestamps are the clock's own time in ticks even
    /// while it is free-running — exactly
    /// [`SenderConfig::rtp_from_clock`](crate::SenderConfig::rtp_from_clock),
    /// and for the reason given there: a compressed picture's sound leaves
    /// as a second, audio-only session, and the two can only be paired by
    /// `mediaclk` if both timelines are functions of the one clock.
    /// A disciplined clock gets that whatever this says.
    pub rtp_from_clock: bool,
    /// When the sender takes a frame from its queue, and which one —
    /// [`SenderConfig::take`](crate::SenderConfig::take) (LAT-03).
    pub take: crate::TakeMode,
    /// Where an earlier session's flow left off, to go on from (OBS-22),
    /// or `None` to start fresh — [`crate::Continuity`].
    pub continues: Option<crate::Continuity>,
}

impl CodedSenderConfig {
    /// A compressed sender with this engine's defaults.
    pub fn new(
        destination: SocketAddrV4,
        media_subtype: impl Into<String>,
        format: VideoFormat,
        width: u32,
        height: u32,
        frame_rate: Rational,
    ) -> Result<Self, StreamError> {
        let this = Self {
            name: "lunalux compressed".to_string(),
            destination,
            interface: InterfaceSelector::Default,
            ttl: 64,
            multicast_loop: lunalux_net::DEFAULT_MULTICAST_LOOP,
            payload_type: 97,
            ssrc: 0x4C55_4E41,
            media_subtype: media_subtype.into(),
            format,
            width,
            height,
            frame_rate,
            total_lines: crate::sender_config::total_lines_for_height(height).unwrap_or(height),
            producer: ProducerFrames::Packed,
            // ADR 0026 decision 4, as the default rather than as advice.
            chroma: Chroma::Yuv444,
            depth: Depth::Ten,
            bpp_x1000: 4000,
            payload_budget: DEFAULT_PAYLOAD_BUDGET,
            rtp_offset: 0,
            sdp_version: 0,
            local_mac: None,
            frame_pool_frames: DEFAULT_SEND_POOL_FRAMES,
            frame_queue_capacity: DEFAULT_SEND_QUEUE_CAPACITY,
            packet_pool_buffers: 2048,
            packet_buffer_bytes: 1500,
            packet_queue_capacity: 4096,
            burst_period_ns: None,
            rtp_from_clock: false,
            take: crate::TakeMode::Queued,
            continues: None,
        };
        this.validate()?;
        Ok(this)
    }

    /// When the sender takes a frame, and which one. See
    /// [`TakeMode`](crate::TakeMode).
    pub fn with_take(mut self, take: crate::TakeMode) -> Self {
        self.take = take;
        self
    }

    /// Send `budget` bytes of RTP payload per datagram, the -22 payload
    /// header included, with the packet pool made to hold them — the
    /// compressed twin of
    /// [`SenderConfig::with_scaled_payload_budget`](crate::SenderConfig::with_scaled_payload_budget),
    /// and the same arithmetic (TR-10).
    ///
    /// A packet buffer holds one datagram, so it follows the budget; the
    /// configured pool and queue scale the other way, so a large-packet
    /// sender ([`LARGE_PACKET_PAYLOAD_BUDGET`](crate::LARGE_PACKET_PAYLOAD_BUDGET))
    /// holds about the bytes a standard one does. The session still
    /// raises both to two frames at its bit rate (MV-22), which a larger
    /// budget makes fewer packets too. The encoder is told the new
    /// boundary through [`Self::codec_packet_boundary`].
    pub fn with_scaled_payload_budget(mut self, budget: usize) -> Self {
        let scale = |count: usize| {
            (count * DEFAULT_PAYLOAD_BUDGET / budget.max(1))
                .max(crate::sender_config::MIN_SCALED_TX_PACKETS)
        };
        self.packet_pool_buffers = scale(self.packet_pool_buffers);
        self.packet_queue_capacity = scale(self.packet_queue_capacity);
        self.payload_budget = budget;
        self.packet_buffer_bytes = budget + st2110_core::rtp::FIXED_HEADER_LEN;
        self
    }

    /// Everything that can be refused before a thread is spawned.
    pub fn validate(&self) -> Result<(), StreamError> {
        if self.width == 0 || self.height == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "a frame of no pixels",
            });
        }
        if self.frame_rate.num == 0 || self.frame_rate.den == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "a frame rate with a zero term is not a rate",
            });
        }
        if self.media_subtype.trim().is_empty() {
            return Err(StreamError::InvalidFramePool {
                reason: "a compressed stream must declare the media subtype it carries",
            });
        }
        // The payload budget has to leave room for coded bytes after the
        // -22 header, and the packet buffer has to hold an RTP header in
        // front of that. Both are caller mistakes, caught here rather than
        // once a second on a session thread.
        if self.payload_budget <= coded::HEADER_LEN {
            return Err(StreamError::InvalidFramePool {
                reason: "the payload budget leaves no room for coded bytes",
            });
        }
        if self.packet_buffer_bytes < st2110_core::rtp::FIXED_HEADER_LEN + self.payload_budget {
            return Err(StreamError::InvalidFramePool {
                reason: "packet buffers are too small for an RTP header plus the payload budget",
            });
        }
        // The raster has to be a geometry this engine can make frames of.
        self.format.frame_bytes(self.width, self.height)?;
        // ...and, for a planar producer, a plane structure it can allocate.
        // 4:2:0 is the only one it cannot, and ADR 0026 decision 4 rules it
        // out on purpose; saying so here means a caller hears it before a
        // session thread exists rather than as frames going nowhere.
        if self.frame_planar_chroma().is_none() {
            return Err(StreamError::InvalidFramePool {
                reason: "4:2:0 frames: ADR 0026 decision 4 carries 4:4:4, never 4:2:0",
            });
        }
        Ok(())
    }

    /// Bytes in one uncompressed frame of this raster.
    pub fn frame_bytes(&self) -> usize {
        self.format
            .frame_bytes(self.width, self.height)
            .unwrap_or(0)
    }

    /// What the codec instance is configured with.
    pub fn codec_config(&self) -> CodecConfig {
        CodecConfig {
            width: self.width,
            height: self.height,
            chroma: self.chroma,
            depth: self.depth,
            bpp_x1000: self.bpp_x1000,
            frame_rate_num: self.frame_rate.num,
            frame_rate_den: self.frame_rate.den,
            packet_boundary: self.codec_packet_boundary(),
        }
    }

    /// The packet boundary the encoder is asked for — **the same number
    /// the packetizer uses** (ruling 4).
    ///
    /// Coded bytes ride behind the -22 payload header, so the bytes
    /// available to the codec are the payload budget less that header.
    /// Asking for the whole budget would produce packets that are one
    /// header too big for every datagram, which the payload format would
    /// then split — legal, and pointless.
    pub fn codec_packet_boundary(&self) -> u32 {
        self.payload_budget.saturating_sub(coded::HEADER_LEN) as u32
    }

    /// What the frames this sender hands a codec **are** (ruling 1).
    ///
    /// For a packed producer that is the wire format's chroma, read from
    /// [`Self::format`]; for a planar producer it is what the producer
    /// says it wrote. Neither is [`Self::chroma`], which is what the codec
    /// was configured to *produce* — the two being different questions is
    /// the whole of ruling 1, and this is the method that keeps them
    /// apart.
    pub fn frame_chroma(&self) -> Chroma {
        match self.producer {
            ProducerFrames::Packed => frame_chroma(self.format.pixel),
            ProducerFrames::Planar { chroma } | ProducerFrames::GpuPlanar { chroma } => chroma,
        }
    }

    /// The depth those frames carry.
    pub fn frame_depth(&self) -> Depth {
        frame_depth(self.format.pixel)
    }

    /// Whether this sender's frames can be platform surfaces.
    ///
    /// The `planar_stage` rule as one sentence: a plugin handed a surface
    /// whose chroma it must convert would have to map it and pass over the
    /// pixels, which is the staging copy the surface path exists to avoid,
    /// so surfaces are asked for only when nothing needs converting.
    pub fn codec_takes_frame_chroma(&self) -> bool {
        self.frame_chroma() == self.chroma
    }

    /// The plane structure this sender's frames have.
    pub fn frame_planar_chroma(&self) -> Option<PlanarChroma> {
        planar_chroma(self.frame_chroma())
    }

    /// Nanoseconds in one frame period.
    pub fn frame_period_ns(&self) -> u64 {
        (1_000_000_000u128 * self.frame_rate.den.max(1) as u128
            / self.frame_rate.num.max(1) as u128) as u64
    }

    /// Nanoseconds of the frame period this sender puts packets in — the
    /// active part of the raster, exactly as for an uncompressed sender.
    pub fn active_window_ns(&self) -> u64 {
        let total = self.total_lines.max(self.height).max(1) as u128;
        (self.frame_period_ns() as u128 * self.height as u128 / total) as u64
    }

    /// The SDP a receiver is handed.
    pub fn to_stream_description(
        &self,
        origin: std::net::Ipv4Addr,
        clock: &ClockQuality,
    ) -> StreamDescription {
        let group = *self.destination.ip();
        // The clock is declared exactly as an uncompressed sender declares
        // it (OBS-10): `ptp=` while it is disciplined, `localmac` while it
        // is not, and one spelling of the MAC. Before, this wrote
        // `localmac` whatever the clock said — a -22 flow from a
        // PTP-locked machine claimed to be free-running.
        let ts_refclk: Vec<TsRefClk> = crate::sender_config::ts_refclk_for(clock, self.local_mac)
            .into_iter()
            .collect();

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
                ttl: group.is_multicast().then(|| self.ttl.min(255) as u8),
                num_addresses: None,
            }),
            source_filter: group.is_multicast().then(|| SourceFilter {
                mode: FilterMode::Incl,
                net_type: "IN".to_string(),
                addr_type: AddrType::IP4,
                dest_address: group.to_string(),
                src_addresses: vec![origin.to_string()],
            }),
            rtcp: None,
            mid: None,
            // The private mapping, written down: `a=rtpmap:<pt>
            // pyrowave/90000`. ADR 0026 decision 3 asks for it to be said
            // plainly, and this line is where it is said.
            rtpmap: vec![RtpMap {
                payload_type: self.payload_type,
                encoding_name: self.media_subtype.clone(),
                clock_rate: st2110_core::VIDEO_RTP_CLOCK_HZ,
                encoding_params: None,
            }],
            payload_type: Some(self.payload_type),
            video_format: Some(self.video_fmtp()),
            audio_format: None,
            ts_refclk,
            mediaclk: Some(MediaClk {
                kind: MediaClkKind::Direct {
                    offset: crate::sender_config::mediaclk_offset(
                        clock,
                        self.rtp_offset,
                        self.rtp_from_clock,
                    ),
                },
            }),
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

    /// The `a=fmtp` parameters, which describe the *picture* and mean the
    /// same thing they do for an uncompressed essence.
    fn video_fmtp(&self) -> VideoFmtp {
        VideoFmtp {
            encoding: VideoEncoding::from_encoding_name(&self.media_subtype),
            // The sampling a *decoder* produces, which is the raster this
            // stream is of.
            sampling: match self.chroma {
                Chroma::Yuv444 => Sampling::YCbCr444,
                Chroma::Yuv420 => Sampling::YCbCr420,
                Chroma::Yuv422 => Sampling::YCbCr422,
            },
            depth: self.depth.bits(),
            width: self.width,
            height: self.height,
            exactframerate: self.frame_rate,
            colorimetry: sdp_colorimetry(self.format.colorimetry),
            // No `PM`: general packing mode is an ST 2110-20 pixel-layout
            // parameter and says nothing about a coded bitstream.
            packing_mode: None,
            smpte_standard_number: Some(CODED_SMPTE_STANDARD_NUMBER.to_string()),
            tp_mode: Some(TpMode::Wide),
            troff: None,
            cmax: None,
            // The datagram's size, as the uncompressed sender declares it
            // (TR-08's `max_udp_for`, ADR 0035 decision 3), and for the
            // same reason: a -22 packet is cut to this sender's payload
            // budget exactly as a -20 one is, and a receiver sized for
            // 1460 truncates every packet of a large one. Left out at
            // standard size (TR-10).
            max_udp: crate::sender_config::max_udp_for(self.payload_budget),
            interlace: false,
            segmented: false,
            unrecognized: Vec::new(),
        }
    }
}

fn sdp_colorimetry(colorimetry: st2110_core::format::Colorimetry) -> Option<model::Colorimetry> {
    use st2110_core::format::Colorimetry as C;
    match colorimetry {
        C::Bt601 => Some(model::Colorimetry::Bt601),
        C::Bt709 => Some(model::Colorimetry::Bt709),
        C::Bt2020 => Some(model::Colorimetry::Bt2020),
        C::Bt2100 => Some(model::Colorimetry::Bt2100),
        C::Unspecified => None,
    }
}

/// What a compressed receiver is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedReceiverConfig {
    pub name: String,
    pub group: SocketAddrV4,
    pub source: Option<std::net::Ipv4Addr>,
    pub interface: InterfaceSelector,
    /// The RTP payload type to accept, or `None` to accept any.
    pub payload_type: Option<u8>,
    /// The SDP media subtype the stream declares — what a plugin is
    /// resolved by.
    pub media_subtype: String,
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub frame_rate: Rational,
    /// What the codec is configured to produce — not what the frames this
    /// receiver asks it to write are. See [`CodedSenderConfig::chroma`].
    pub chroma: Chroma,
    pub depth: Depth,
    /// Largest coded unit this session will rebuild. See
    /// [`DEFAULT_MAX_CODED_UNIT_BYTES`].
    pub max_coded_unit_bytes: usize,
    pub frame_pool_frames: usize,
    pub frame_queue_capacity: usize,
    pub packet_pool_buffers: usize,
    pub packet_buffer_bytes: usize,
    pub packet_queue_capacity: usize,
    /// How decoded frames are handed over. [`ConsumerFrames::Packed`]
    /// unless a consumer that can take GPU planes asks (LX-09).
    pub consumer: ConsumerFrames,
    /// The sender's own `MAXUDP`, exactly as declared — the compressed
    /// twin of [`ReceiverConfig::declared_max_udp`](crate::ReceiverConfig::declared_max_udp),
    /// kept for [`Self::declined_for_cap`] (TR-10). `None` is the standard
    /// 1460.
    pub declared_max_udp: Option<u32>,
}

impl CodedReceiverConfig {
    /// Read a compressed stream's description into a receiver
    /// configuration.
    ///
    /// Declines clearly rather than guessing (frame-model.md): a
    /// description that is not video, has no typed format, or declares an
    /// *uncompressed* essence comes back as a named [`ConfigError`]. The
    /// last of those matters — `a=rtpmap:96 raw/90000` is a perfectly good
    /// stream and this is simply not the session for it.
    pub fn from_stream_description(description: &StreamDescription) -> Result<Self, ConfigError> {
        let (index, media) = description
            .media
            .iter()
            .enumerate()
            .find(|(_, m)| m.media_type == MediaType::Video)
            .ok_or(ConfigError::NoMediaSection)?;

        let fmtp = media
            .video_format
            .as_ref()
            .ok_or(ConfigError::MissingVideoFormat { index })?;

        if !fmtp.encoding.needs_codec() {
            return Err(ConfigError::NotCompressed {
                index,
                encoding: fmtp.encoding.to_string(),
            });
        }
        // `a=fmtp`'s sampling describes the *essence* — what a decoder
        // produces — which is what the codec is configured for. A 4:2:2
        // stream is a codec configured 4:2:2 where one exists, and this
        // is where a sender's declaration is read back symmetrically.
        let chroma = match fmtp.sampling {
            Sampling::YCbCr444 => Chroma::Yuv444,
            Sampling::YCbCr420 => Chroma::Yuv420,
            Sampling::YCbCr422 => Chroma::Yuv422,
            ref other => {
                return Err(ConfigError::UnsupportedSampling {
                    value: other.to_string(),
                })
            }
        };
        let depth = match fmtp.depth {
            8 => Depth::Eight,
            10 => Depth::Ten,
            12 => Depth::Twelve,
            value => return Err(ConfigError::UnsupportedDepth { value }),
        };

        let packet_buffer_bytes = crate::config::declared_packet_buffer_bytes(fmtp.max_udp);
        let group = SocketAddrV4::new(
            media
                .connection
                .as_ref()
                .or(description.connection.as_ref())
                .and_then(|c| c.address.parse().ok())
                .ok_or(ConfigError::MissingConnection { index })?,
            media.port,
        );

        Ok(Self {
            // **RFC 4566 spells "no name" as a single space** (`s= `), and
            // an empty `s=` line means the same thing — so a description
            // that declines to name itself must fall back to something a
            // person can read, or every line about this stream has a
            // blank where the others have a name. The raw path has done
            // exactly this since M2-02 and it was simply never mirrored
            // here; `probe live` carried a local workaround for it, now
            // removed.
            name: match description.session_name.trim().is_empty() {
                true => group.to_string(),
                false => description.session_name.clone(),
            },
            group,
            source: media
                .source_filter
                .as_ref()
                .and_then(|f| f.src_addresses.first())
                .and_then(|a| a.parse().ok()),
            interface: InterfaceSelector::Default,
            payload_type: media.payload_type,
            media_subtype: fmtp.encoding.encoding_name().to_string(),
            // The raster a decoder produces. Wire-native pixel formats are
            // `st2110-core`'s business and a compressed stream's decoded
            // output is whatever the plugin writes, so this is the
            // geometry and colorimetry the description declared.
            format: VideoFormat::ycbcr422_10(match fmtp.colorimetry {
                Some(model::Colorimetry::Bt601) => st2110_core::format::Colorimetry::Bt601,
                Some(model::Colorimetry::Bt2020) => st2110_core::format::Colorimetry::Bt2020,
                Some(model::Colorimetry::Bt2100) => st2110_core::format::Colorimetry::Bt2100,
                Some(model::Colorimetry::Bt709) => st2110_core::format::Colorimetry::Bt709,
                _ => st2110_core::format::Colorimetry::Unspecified,
            }),
            width: fmtp.width,
            height: fmtp.height,
            frame_rate: fmtp.exactframerate,
            chroma,
            depth,
            max_coded_unit_bytes: DEFAULT_MAX_CODED_UNIT_BYTES,
            frame_pool_frames: crate::DEFAULT_FRAME_POOL_FRAMES,
            frame_queue_capacity: crate::DEFAULT_FRAME_QUEUE_CAPACITY,
            // Sized from what the sender declared, as the uncompressed
            // receiver is (TR-08): `MAXUDP` + 8, never below the standard
            // buffer, never above the ceiling; the pool scaled to hold
            // about the same bytes (ADR 0035 decisions 3 and 8, TR-10).
            // These used to be the fixed 1500, which truncated every
            // packet of a large-packet -22 stream.
            packet_pool_buffers: crate::config::scaled_packet_pool_buffers(packet_buffer_bytes),
            packet_buffer_bytes,
            packet_queue_capacity: crate::DEFAULT_PACKET_QUEUE_CAPACITY,
            consumer: ConsumerFrames::Packed,
            declared_max_udp: fmtp.max_udp,
        })
    }

    /// Refuse this description if its sender declares a bigger datagram
    /// than `cap`, this machine's advertised limit (`None` is 1460) —
    /// [`ReceiverConfig::declined_for_cap`](crate::ReceiverConfig::declined_for_cap),
    /// for a compressed stream (ADR 0035 decision 5, TR-10). Call it
    /// before anything is joined.
    pub fn declined_for_cap(&self, cap: Option<u32>) -> Result<(), ConfigError> {
        crate::config::declined_for_cap(self.declared_max_udp, cap)
    }

    /// What the decoder instance is configured with.
    pub fn codec_config(&self) -> CodecConfig {
        CodecConfig {
            width: self.width,
            height: self.height,
            chroma: self.chroma,
            depth: self.depth,
            bpp_x1000: 0,
            frame_rate_num: self.frame_rate.num,
            frame_rate_den: self.frame_rate.den,
            // A decoder is not packetizing anything, so it has no use for
            // a boundary and the ABI says so. Zero is "the codec's own
            // default", which for a decoder means nothing at all.
            packet_boundary: 0,
        }
    }

    /// What the frames this receiver asks a codec to write **are**
    /// (ruling 1).
    pub fn frame_chroma(&self) -> Chroma {
        frame_chroma(self.format.pixel)
    }

    /// The depth those frames carry.
    pub fn frame_depth(&self) -> Depth {
        frame_depth(self.format.pixel)
    }

    /// Bytes in one decoded frame.
    pub fn frame_bytes(&self) -> usize {
        self.format
            .frame_bytes(self.width, self.height)
            .unwrap_or(0)
    }

    /// Everything that can be refused before a thread is spawned.
    pub fn validate(&self) -> Result<(), StreamError> {
        if self.max_coded_unit_bytes == 0 || self.max_coded_unit_bytes > MAX_CODED_UNIT_BYTES {
            return Err(StreamError::InvalidFramePool {
                reason: "the coded-unit scratch must be between one byte and the format's ceiling",
            });
        }
        self.format.frame_bytes(self.width, self.height)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compressed description, with whatever `s=` line is wanted.
    fn sdp_named(session_name: &str) -> String {
        format!(
            "v=0\r\n\
             o=- 1 1 IN IP4 10.0.0.2\r\n\
             s={session_name}\r\n\
             t=0 0\r\n\
             m=video 5004 RTP/AVP 97\r\n\
             c=IN IP4 239.10.10.7/255\r\n\
             a=rtpmap:97 pyrowave/90000\r\n\
             a=fmtp:97 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
             exactframerate=60\r\n"
        )
    }

    fn coded_name(session_name: &str) -> String {
        let parsed = lunalux_sdp::parse(&sdp_named(session_name)).expect("the description parses");
        CodedReceiverConfig::from_stream_description(&parsed.description)
            .expect("a compressed description is receivable")
            .name
    }

    /// The same description with `raw` in its `a=rtpmap`, through the
    /// uncompressed door — so the two paths can be compared on the one
    /// thing that differs.
    fn raw_name(session_name: &str) -> String {
        let text = sdp_named(session_name).replace("pyrowave/90000", "raw/90000");
        let parsed = lunalux_sdp::parse(&text).expect("the description parses");
        crate::ReceiverConfig::from_stream_description(&parsed.description)
            .expect("an uncompressed description is receivable")
            .name
    }

    #[test]
    fn a_named_stream_is_called_what_its_description_calls_it() {
        assert_eq!(coded_name("Camera 3"), "Camera 3");
        assert_eq!(raw_name("Camera 3"), "Camera 3");
    }

    /// **RFC 4566 spells "no name" as a single space** (`s= `), and an
    /// empty `s=` line means the same thing. Either way the stream still
    /// has to be called something a person can read, or every line about
    /// it has a blank where the others have a name.
    ///
    /// The raw path has fallen back to the address since M2-02; the coded
    /// path took the session name verbatim until C-07, and `probe live`
    /// carried a local workaround for it. Both doors, one answer.
    #[test]
    fn a_stream_that_declines_to_name_itself_is_called_by_its_address() {
        for unnamed in [" ", "", "   "] {
            assert_eq!(
                coded_name(unnamed),
                "239.10.10.7:5004",
                "a compressed stream named {unnamed:?} must fall back to its address"
            );
            assert_eq!(
                raw_name(unnamed),
                "239.10.10.7:5004",
                "an uncompressed stream named {unnamed:?} must fall back to its address"
            );
        }
    }

    /// A name padded with spaces is still a name, and must not fall
    /// through to the address.
    ///
    /// What it comes back *as* is the parser's business, not this
    /// module's: `lunalux-sdp` normalises an `s=` line's surrounding
    /// whitespace away, which is why the guard asks whether the trimmed
    /// name is empty rather than comparing against `" "` literally. Both
    /// spellings of "unnamed" that RFC 4566 permits then collapse to one
    /// question, and a name that merely had padding keeps its identity.
    #[test]
    fn a_padded_name_is_still_a_name() {
        assert_eq!(coded_name("  Camera 3  "), "Camera 3");
        assert_eq!(raw_name("  Camera 3  "), "Camera 3");
    }

    /// A 4K PyroWave sender, at standard size or ADR 0035's one large one.
    fn sender(large: bool) -> CodedSenderConfig {
        let config = CodedSenderConfig::new(
            SocketAddrV4::new(std::net::Ipv4Addr::new(239, 10, 10, 7), 5004),
            "pyrowave",
            VideoFormat::ycbcr422_10(st2110_core::format::Colorimetry::Bt709),
            3840,
            2160,
            Rational::new(60, 1),
        )
        .expect("a 4K compressed sender");
        match large {
            true => config.with_scaled_payload_budget(crate::LARGE_PACKET_PAYLOAD_BUDGET),
            false => config,
        }
    }

    /// The receiver a machine would build from `sender`'s own file.
    fn received(sender: &CodedSenderConfig) -> (String, CodedReceiverConfig) {
        use lunalux_timebase::TimeBase;
        let clock = lunalux_timebase::SystemTimeBase::new().quality();
        let text = sender
            .to_stream_description(std::net::Ipv4Addr::LOCALHOST, &clock)
            .to_sdp_string();
        let parsed = lunalux_sdp::parse(&text).expect("our own file parses");
        let config = CodedReceiverConfig::from_stream_description(&parsed.description)
            .expect("our own compressed file is receivable");
        (text, config)
    }

    /// TR-10: a large-packet compressed sender says `MAXUDP=8020` — the
    /// datagram, UDP header included, exactly as the uncompressed one does
    /// — and a standard one says nothing.
    #[test]
    fn a_large_packet_compressed_sender_declares_its_datagram() {
        let (standard, _) = received(&sender(false));
        assert!(!standard.contains("MAXUDP"), "{standard}");

        let large = sender(true);
        assert_eq!(large.payload_budget, 8000);
        assert_eq!(large.packet_buffer_bytes, 8000 + 12);
        assert_eq!(
            large.codec_packet_boundary(),
            8000 - coded::HEADER_LEN as u32
        );
        assert!(large.validate().is_ok());
        let (text, _) = received(&large);
        assert!(text.contains("MAXUDP=8020"), "{text}");
    }

    /// TR-10: the compressed receiver sizes its buffers from the
    /// declaration (+8, TR-08's margin for an older sender), and holds
    /// about the same bytes as a standard one in fewer, bigger buffers.
    #[test]
    fn a_compressed_receiver_is_sized_from_the_senders_maxudp() {
        let (_, standard) = received(&sender(false));
        assert_eq!(standard.declared_max_udp, None);
        assert_eq!(
            standard.packet_buffer_bytes,
            crate::DEFAULT_PACKET_BUFFER_BYTES
        );
        assert_eq!(
            standard.packet_pool_buffers,
            crate::DEFAULT_PACKET_POOL_BUFFERS
        );

        let (_, large) = received(&sender(true));
        assert_eq!(large.declared_max_udp, Some(8020));
        assert_eq!(large.packet_buffer_bytes, 8028);
        let bytes = |c: &CodedReceiverConfig| c.packet_pool_buffers * c.packet_buffer_bytes;
        assert!(large.packet_pool_buffers < standard.packet_pool_buffers);
        assert!(
            bytes(&large) <= bytes(&standard) * 11 / 10,
            "{} bytes against {}",
            bytes(&large),
            bytes(&standard)
        );
    }

    /// TR-10: a machine that has not said it takes large packets refuses
    /// a large compressed stream before anything is joined; one that has,
    /// takes it; a standard stream is never refused.
    #[test]
    fn a_large_compressed_stream_is_refused_above_this_machines_cap() {
        let (_, standard) = received(&sender(false));
        let (_, large) = received(&sender(true));
        assert_eq!(standard.declined_for_cap(None), Ok(()));
        assert_eq!(large.declined_for_cap(Some(8960)), Ok(()));
        assert_eq!(
            large.declined_for_cap(None),
            Err(ConfigError::MaxUdpAboveCap {
                declared: 8020,
                cap: 1460
            })
        );
    }
}
