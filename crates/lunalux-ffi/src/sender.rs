//! The sender half of the C ABI: describe a stream, open it, fill frames,
//! close.
//!
//! O-02 built the receiver half because the OBS *source* was the whole
//! consumer. O-03 is the other direction — an OBS scene leaving this
//! machine as an ST 2110-20 flow — and this is the door it goes through.
//! The shape mirrors [`crate::receiver`] deliberately, because a consumer
//! that has learned one half should not have to learn a second set of
//! rules for the other.
//!
//! # The one asymmetry worth knowing
//!
//! A receiver is configured by an SDP it is *given*; a sender is
//! configured by [`LlSenderConfig`] and *generates* the SDP. That is
//! `lunalux-stream`'s own rule (`sender_config.rs`: "a sender declares what
//! it is, never what it wishes it were"), not a choice made here, and it is
//! why there are two ways to ask for the description:
//!
//! - [`lunalux_sender_describe`] answers for a sender that does not exist
//!   yet — what it *would* send, which is what a standing NMOS sender is
//!   advertised by before a controller has enabled it (ADR 0022, and
//!   `SenderRegistration::controllable`).
//! - [`lunalux_sender_sdp`] answers for a running one, and is the
//!   authority: its `o=` line carries the address the flow actually leaves
//!   from and its `ts-refclk` what the clock actually said at session
//!   start, neither of which is knowable before the sockets are open.
//!
//! # The frame contract, which is the receiver's read backwards
//!
//! The receive path hands C a window into a pooled buffer and takes it back
//! at [`crate::receiver::lunalux_video_frame_release`]. The send path does
//! the same in reverse: [`lunalux_sender_acquire`] hands out a **writable**
//! window into a pooled frame buffer, the host fills it with wire-native
//! pixel groups, and [`lunalux_sender_submit`] takes the token back and
//! queues the frame. Nothing is copied on this side of the wall — a host
//! that packs its pixels straight into the buffer has packed them into the
//! bytes the packetizer will read.
//!
//! Every [`LL_OK`] from `acquire` therefore owes exactly one `submit` or
//! one [`lunalux_sender_frame_release`], and for the same reason the
//! receive path's token does: a lost token is a pool buffer that never
//! comes back, and a sender whose pool empties has no frame to send on the
//! next tick of its media clock (counted as `slots_skipped`, never a
//! silent stall).
//!
//! # Backpressure is not failure
//!
//! `acquire` returns [`LL_AGAIN`] when every buffer is still in flight.
//! That is the producer being ahead of the media clock, which is ordinary;
//! the answer is to drop that frame and offer the next one, never to wait.
//! Nothing here blocks, so a host's video thread may call all of it.
//!
//! # A compressed sender is the same sender (OBS-10)
//!
//! Name a codec in [`LlSenderConfig::codec`] and the flow leaves as ST
//! 2110-22 instead of -20 — and **nothing else about this surface
//! changes**. The host still acquires wire-native pgroup buffers and fills
//! them exactly as it did; the session unpacks them into the planar
//! samples a codec takes (ruling 8) and encodes them on its own thread.
//! That is app-family invariant 2 — a producer learns nothing new because
//! the essence is compressed — held at the C boundary too.
//!
//! Two things are different, and both are said rather than hidden:
//!
//! - **The sound is a second session.** The engine's compressed sender
//!   carries video only, so a compressed sender with an
//!   [`LlSenderConfig::audio_destination`] opens an audio-only session
//!   beside it on the same engine, and [`lunalux_sender_audio_push`] feeds
//!   that. Both sessions stamp their RTP timestamps from the one clock they
//!   share (`rtp_from_clock`), so their two `a=mediaclk:direct=0` lines are
//!   true of one timeline and a receiver pairs them as it would one
//!   session's two essences. The description is still one file with two
//!   media sections, and NMOS still sees two senders.
//! - **Encoding costs time, and it is reported.** [`LlSenderStats`] carries
//!   the encode and unpack milliseconds, and
//!   [`lunalux_sender_take_interval`] gives a host the figure for the last
//!   interval alone — which is what a host needs in order to *refuse* a
//!   rate the codec cannot keep up with rather than watch it drop frames.
//!
//! # A planar door, for a host whose pixels are planar already (OBS-11)
//!
//! Handing a codec pgroups costs a pass the codec does not want: the
//! session unpacks them into planar samples (ruling 8), and because the
//! frames are then 4:2:2 against a codec configured 4:4:4 they stay in
//! host memory and the plugin converts again (`planar_stage`'s surface
//! rule). OBS-10 measured the result on the M2 — 2 ms of unpack and 6.8–11
//! ms of encode at 1080p60, against 1.77 ms for the wall, whose frames are
//! planar 4:4:4 in `IOSurface`s from the start.
//!
//! A compressed sender opened with [`LL_FRAMES_PLANAR_444`] in
//! [`LlSenderConfig::frames`] is the wall's path (MV-02's
//! `ProducerFrames::Planar`) at the C boundary. The host writes planar
//! 4:4:4 16-bit samples through [`lunalux_sender_fill_planar`], straight
//! into the frame the codec will read — on a Mac, the `IOSurface`s
//! themselves — and nothing unpacks or converts anywhere after that.
//!
//! It is a *fill* call rather than an acquire and a submit because a
//! surface has to be locked for the CPU to write it, and a lock held across
//! the C boundary is a lock a host can forget. The engine takes a frame,
//! maps it, calls the host's function with the three planes, unmaps it and
//! queues it — so the lock lives exactly as long as the host's write, and
//! a host cannot submit a frame it did not finish or leave one mapped.

use std::ffi::{c_char, c_void, CStr};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lunalux_codec_host::{Chroma, CodecPlugin, Depth};
use lunalux_net::{InterfaceSelector, ThreadReservation};
use lunalux_sdp::model::{MediaType, Rational, StreamDescription};
use lunalux_stream::{
    host_clock_identity, AudioConfig, CodedSender, CodedSenderConfig, Continuity, Delivery,
    FrameBuf, ProducerFrames, SenderConfig, SessionId, StreamError, TakeMode,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::audio::{AudioFormat, SampleFormat};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::audio::{AudioRing, RingSource};
use crate::codec::{self, Wanted};
use crate::engine::{into_token, lock, null_arg, LlEngine, SharedEngine};
use crate::error::{
    clear_error, set_error, LL_AGAIN, LL_ERR_CODEC, LL_ERR_CONFIG, LL_ERR_OPEN, LL_ERR_PANIC, LL_OK,
};
use crate::guard;
use crate::receiver::{interface_selector, into_c_string, LlColorimetry};

/// The sampling frequency this ABI sends audio at.
///
/// ST 2110-30's conformance level A, and what every 2110 device on a plant
/// speaks. Not configurable for the reason `LlSenderConfig::audio_channels`
/// gives: a format matrix nobody has interoperated against would be surface
/// without evidence behind it.
const AUDIO_SAMPLE_RATE: u32 = 48_000;

/// [`LlSenderConfig::frames`]: the host fills wire-native ST 2110-20 pixel
/// groups through [`lunalux_sender_acquire`] and [`lunalux_sender_submit`].
/// What every sender took before OBS-11, and the zero a host that has not
/// heard of the field passes.
pub const LL_FRAMES_PGROUPS: u32 = 0;

/// [`LlSenderConfig::frames`]: the host writes **planar 4:4:4** samples
/// through [`lunalux_sender_fill_planar`] (OBS-11). Three full-size planes
/// — Y, Cb, Cr — of native-endian 16-bit samples at the codec boundary's
/// full-range scaling (`codec-plugin.md` ruling 3: a 10-bit sample `c` is
/// `c << 6 | c >> 4`). A compressed sender only; the codec is configured
/// 4:4:4 (ADR 0026 decision 4), so these frames are exactly what it takes
/// and nothing converts them.
pub const LL_FRAMES_PLANAR_444: u32 = 1;

/// [`LlSenderConfig::take`]: every frame is sent, in order, taken one frame
/// period ahead of its slot — **the default, and zero**, so a host that
/// zero-initialises its config is unchanged (LAT-03).
pub const LL_TAKE_QUEUED: u32 = 0;

/// [`LlSenderConfig::take`]: a **live** producer's take (LAT-03). The
/// sender takes the newest frame waiting as late as it can still meet its
/// slot — the slot less the lead it measures it needs, its encode included
/// for a compressed sender — and drops the older ones, counting them in
/// [`LlSenderStats::frames_superseded`]. For a host whose picture is live
/// (OBS's output), where the frame it has now is the one to send.
pub const LL_TAKE_LIVE: u32 = 1;

/// An opaque sender handle, as C sees it.
///
/// Not `repr(C)`, for the same reason [`LlEngine`] is not: C holds the
/// pointer and hands it back.
pub struct LlSender {
    /// Kept so [`lunalux_sender_free`] can stop this handle's session, and
    /// so the `Engine` outlives every handle cut from it.
    engine: SharedEngine,
    video: Video,
    info: LlSenderInfo,
    /// The buffer between the host's audio callback and this sender's
    /// audio essence, or `None` for a video-only sender. See
    /// [`crate::audio`] for the whole of its contract.
    audio: Option<Arc<AudioRing>>,
}

/// The session (or sessions) behind one handle.
enum Video {
    /// ST 2110-20, and its audio as an essence of the same session.
    Raw {
        session: SessionId,
        sender: Box<lunalux_stream::Sender>,
    },
    /// ST 2110-22 (OBS-10). See the module docs on why the sound is a
    /// second session.
    Coded {
        sender: Box<CodedSender>,
        /// The programme's sound as an audio-only session, or `None` for a
        /// video-only sender.
        audio: Option<Box<lunalux_stream::Sender>>,
        /// Frames the host handed over. Counted here because the engine's
        /// compressed counters start at what the session did with them.
        submitted: AtomicU64,
    },
}

/// Which essence of a sender a description should describe.
///
/// A sender carrying both video and audio has one description with two
/// media sections, which is what a receiver wants and what
/// [`lunalux_sender_sdp`] hands out by default. NMOS wants something
/// different: IS-04 has no way to say "one sender, two flows", so a host
/// that wants both essences routable registers **two senders, each with a
/// single-essence description**. This is how it asks for one.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlEssence {
    /// Every essence this sender carries — the file to hand a receiver.
    All = 0,
    /// The `m=video` section alone.
    Video = 1,
    /// The `m=audio` section alone.
    Audio = 2,
}

/// Everything a sender needs to be told, with nothing left to interpret.
///
/// Only the pixel format is missing, and deliberately: this ABI sends
/// YCbCr 4:2:2 10-bit progressive and nothing else, which is what
/// `lunalux-stream` packetizes and what the receive half already unpacks.
/// A field offering a choice that does not exist would be a lie in a
/// header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LlSenderConfig {
    /// The SDP session name (`s=`) and the name in logs. Null or empty
    /// takes `<address>:<port>`, which is what `lunalux-stream` defaults
    /// to.
    pub name: *const c_char,
    /// Where the RTP goes: `"239.21.10.9:5004"`, or a unicast address for
    /// a loopback or point-to-point flow. Required.
    pub destination: *const c_char,
    /// Which interface to leave by — a kernel name (`"en7"`) or an IPv4
    /// address. Null or empty leaves the choice to the kernel, which is
    /// right on a single-homed host and wrong on any machine with a media
    /// network and a management network. It is also where the `localmac`
    /// clock identity in the SDP comes from.
    pub interface: *const c_char,
    /// Picture width in pixels. Must be even: a 4:2:2 pixel group carries
    /// two.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Frame rate numerator, exact — `60000` with `fps_den` `1001`, never
    /// a rounded `59.94`.
    pub fps_num: u32,
    /// Frame rate denominator; `1` for the integer rates.
    pub fps_den: u32,
    /// The colorimetry to **declare**. Nothing is converted: this says
    /// what the pixels handed to [`lunalux_sender_submit`] already are, so
    /// a host must pass what its own compositor produced rather than a
    /// preference. Zero (`LlColorimetry_Unspecified`) declares none, which
    /// leaves a receiver to guess — say BT.709 if that is what it is.
    pub colorimetry: LlColorimetry,
    /// Multicast TTL, and the `/<ttl>` suffix on the SDP's `c=` line. Zero
    /// takes this project's default.
    pub ttl: u32,
    /// Non-zero asks the IP stack to loop this host's own multicast back
    /// to sockets on the same machine. Off is right for every real flow;
    /// a self-interop test on one box is the reason it exists.
    pub multicast_loop: i32,
    /// Where the ST 2110-30 audio essence goes: `"239.21.10.9:5006"`.
    /// **Null or empty is a video-only sender** — no audio socket, no
    /// `m=audio` section, and [`lunalux_sender_audio_push`] refuses by
    /// name.
    ///
    /// A separate address and port from the video, because 2110 carries
    /// each essence as its own flow so a receiver can take the sound
    /// without the picture's bandwidth. Two past the video port is the
    /// project's own default and what `lunalux-pattern` uses; the video
    /// flow's RTCP owns the port in between.
    pub audio_destination: *const c_char,
    /// Channels in one sample frame. Zero means two, which is what almost
    /// every plant carries and what a host that has not thought about it
    /// wants.
    ///
    /// The format itself is not a field: this ABI sends **L24 at 48 kHz**,
    /// ST 2110-30's conformance level A, because that is what every 2110
    /// device speaks and a format matrix nobody has interoperated against
    /// would be surface without evidence.
    pub audio_channels: u16,
    /// Microseconds of audio in one packet (`a=ptime`). **Zero takes ST
    /// 2110-30's 1 ms**, which is what an ordinary 2110-30 receiver
    /// expects.
    ///
    /// It is a field because one real receiver needs it to be. A
    /// Blackmagic converter advertises 2ch/1 ms in its NMOS capabilities
    /// and answers `200` to that carve — then silently declines to embed
    /// it into its SDI output, and embeds only its native **16 channels
    /// at 125 µs** (measured at the bench, 2026-09-21; see PTP-02's
    /// notes). Receiver capabilities are advertising, not behaviour.
    ///
    /// Shorter packets are not free: at 125 µs an essence sends eight
    /// times as many datagrams as at 1 ms for the same audio. Pass zero
    /// unless something at the far end has told you otherwise.
    pub audio_packet_time_us: u32,
    /// The codec to send the picture with (OBS-10): **null, empty or
    /// `"raw"` is uncompressed ST 2110-20**, which is what every sender was
    /// before this field. Anything else is a codec id or SDP media subtype
    /// — `"pyrowave"` — and the flow leaves as ST 2110-22, advertised as
    /// `video/<subtype>`.
    ///
    /// The plugin is loaded from [`codec_dir`](Self::codec_dir) at open (and
    /// at describe). No plugin answering to the name, or one that cannot
    /// encode, is [`LL_ERR_CODEC`] with a sentence naming the directory and
    /// what did load there.
    pub codec: *const c_char,
    /// Where codec plugins are looked for. Null or empty is this user's own
    /// codec directory (`~/Library/Application Support/LunaLux/codecs` on a
    /// Mac, `~/.local/share/lunalux/codecs` on Linux). Ignored for an uncompressed sender.
    pub codec_dir: *const c_char,
    /// Target bits per pixel × 1000 for a compressed sender: `4000` is 4
    /// bpp, camera content's working figure and the wall's `--resend-bpp`
    /// default; `400` is where C-01 measured a luma ramp going
    /// transparent. **Zero takes 4 bpp.** Ignored for an uncompressed
    /// sender.
    pub bpp_x1000: u32,
    /// What shape of frame the host will hand over (OBS-11):
    /// [`LL_FRAMES_PGROUPS`] (zero) or [`LL_FRAMES_PLANAR_444`].
    ///
    /// Planar is for a **compressed** sender: an uncompressed one sends
    /// pgroups, which is what ST 2110-20 is, and refuses it with
    /// [`LL_ERR_CONFIG`] rather than converting on the host's behalf. Any
    /// other value is refused by name too.
    pub frames: u32,
    /// Frames to hold in this sender's delivery queue before the newest
    /// evicts the oldest, and a matching pool of buffers to fill them from
    /// (OBS-15). **Zero takes the engine's own default** — three queued,
    /// which is what every sender used before this field existed — and the
    /// pool is sized two frames deeper than the queue either way, the same
    /// margin [`lunalux_stream::SenderConfig::with_frame_buffers`]'s own
    /// doc names: something has to be left for the producer to fill.
    ///
    /// A deeper queue is latency, not correctness: it exists so a host
    /// whose own render thread stalls for a few frame periods sends the
    /// picture it made late rather than none at all, at the cost of that
    /// many frame periods of extra delay.
    pub frame_queue_frames: u32,
    /// How much audio the ring between this host's callback and the
    /// sender holds, milliseconds (OBS-15). **Zero takes the engine's own
    /// default** ([`crate::audio::AUDIO_RING_MS`]). Ignored on a
    /// video-only sender.
    ///
    /// This is capacity, not the steady delay a host actually runs at —
    /// see the ring's own docs. A host that means to hold more audio
    /// banked ahead of the wire (OBS-15's *Audio safety margin*) needs
    /// both: this, so the ring has room for it, and its own buffering
    /// ahead of [`lunalux_sender_audio_push`] to actually fill it.
    pub audio_ring_ms: u32,
    /// Non-zero: send the **audio essence alone** — no picture on the wire,
    /// none in the description (OBS-17: an operator's *Send video* off with
    /// *Send audio* on). Needs `audio_destination`; the picture's fields
    /// and `codec` are then ignored, and the host must not acquire or
    /// submit frames. **Zero is every sender before this field existed**,
    /// so a host that zero-initialises its config is unchanged.
    pub audio_only: i32,
    /// Bytes of RTP payload per video datagram (OBS-18, ADR 0035
    /// decision 2). **Zero takes the standard size** (1208), which is what
    /// every sender was before this field. The one other size a host
    /// should ask for is `8000`, "large packets": the description then
    /// declares `MAXUDP`, and only a LunaLux receiver on a jumbo network
    /// takes it. A budget whose datagrams the media interface's MTU cannot
    /// carry is refused with [`LL_ERR_CONFIG`], naming both numbers.
    /// Ignored on an audio-only sender.
    pub payload_budget: u32,
    /// When the sender takes a frame, and which one (LAT-03):
    /// [`LL_TAKE_QUEUED`] (zero, every sender before this field) or
    /// [`LL_TAKE_LIVE`]. Any other value is refused with
    /// [`LL_ERR_CONFIG`]. Ignored on an audio-only sender. Sound is built
    /// per packet, just before it leaves, either way.
    pub take: u32,
    /// Where an earlier sender of this stream left off, for this one to go
    /// on from (OBS-22): what [`lunalux_sender_finish`] wrote when that one
    /// stopped. **Null starts fresh**, which is every sender before this
    /// field. Each flow this sender carries that `continue_from` describes
    /// (`video`, `audio`) starts at its next sequence number and asks for
    /// its source port, so a receiver still routed to the stream counts no
    /// loss across a restart; a flow it does not describe starts fresh.
    /// Whether the earlier sender was the same stream is the host's to
    /// judge — the same destination is what makes it so.
    pub continue_from: *const LlSenderContinuity,
}

/// Where a sender's flows left off (OBS-22) — written by
/// [`lunalux_sender_finish`], read back through
/// [`LlSenderConfig::continue_from`] by the sender that restarts the stream.
///
/// A host restarts a sender to change how it is built (a packet size, an
/// audio margin, a take), and what goes out after is the same stream.
/// Started fresh, each flow's sequence number began at its usual value again
/// and its source port was new, and a receiver still routed to it counted
/// the jump as loss (OBS-21). Going on from this, the sequence runs on as
/// RTP says a source that pauses does, and the port is the one it had
/// whenever that port is still free.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct LlSenderContinuity {
    /// Non-zero if the sender carried a picture, and the two fields below
    /// describe it.
    pub video: i32,
    /// The extended sequence number the picture's next packet carries: the
    /// low half is the RTP sequence number, the high half the 2110-20 (or
    /// -22) payload header's extension.
    pub video_next_sequence: u32,
    /// The source port the picture left from.
    pub video_source_port: u16,
    /// The source port the sound left from.
    pub audio_source_port: u16,
    /// Non-zero if the sender carried sound, and `audio_next_sequence` and
    /// `audio_source_port` describe it.
    pub audio: i32,
    /// The RTP sequence number the sound's next packet carries.
    pub audio_next_sequence: u16,
}

/// What a sender is, read once at open.
///
/// [`frame_bytes`](Self::frame_bytes) and [`row_bytes`](Self::row_bytes)
/// are the two a host has to have and must not derive: they are the size of
/// the buffer [`lunalux_sender_acquire`] hands out and the stride the pixel
/// groups are packed at.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlSenderInfo {
    /// Picture width in pixels, as configured.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Frame rate numerator, exact.
    pub fps_num: u32,
    /// Frame rate denominator.
    pub fps_den: u32,
    /// Bytes in one whole wire-native frame — the length of every buffer
    /// [`lunalux_sender_acquire`] hands out.
    pub frame_bytes: usize,
    /// Bytes per packed scan row, which is `(width / 2) * 5` for this
    /// format. Read it rather than recomputing it, the same rule the
    /// receive half states.
    pub row_bytes: usize,
    /// The RTP port this flow's Sender Reports go to, or zero if it is
    /// emitting none.
    pub rtcp_port: u16,
    /// Channels this sender's audio essence carries, or **zero for a
    /// video-only sender** — which is the flag to read before calling
    /// [`lunalux_sender_audio_push`].
    pub audio_channels: u16,
    /// The audio essence's sampling frequency, which is also its RTP clock
    /// rate. Zero on a video-only sender.
    pub audio_sample_rate: u32,
    /// Non-zero if the picture leaves compressed (ST 2110-22). The frames a
    /// host fills are the same wire-native pgroups either way; this is for
    /// saying what the stream is, and for knowing the encode figures in
    /// [`LlSenderStats`] mean something.
    pub compressed: i32,
    /// Non-zero if this sender takes planar frames through
    /// [`lunalux_sender_fill_planar`] — and then
    /// [`frame_bytes`](Self::frame_bytes) and [`row_bytes`](Self::row_bytes)
    /// are zero, because it has no pgroup buffer to describe.
    pub planar: i32,
    /// Non-zero if the frames this sender hands its codec are platform
    /// surfaces (`IOSurface` on a Mac) — the path C-04 measured at 1.77 ms
    /// a 1080p frame. **Asserted, not assumed**: it needs the frames'
    /// chroma to be the codec's, and the system can refuse the allocation,
    /// in which case the frames are host memory and this says so.
    pub surface_path: i32,
    /// The real-time scheduling reservation actually in force on this
    /// sender's own thread, read back from the kernel at open (OBS-15).
    /// Fixed for the life of the sender — this is what a host logs at
    /// start and shows in a diagnostics panel.
    pub realtime: LlThreadReservation,
}

/// A real-time scheduling reservation, or the honest absence of one — the
/// C mirror of [`lunalux_net::ThreadReservation`] (see its own docs for what
/// each platform's fields mean and why a refusal is ordinary rather than an
/// error).
///
/// This crate does not compose the sentence a host shows an operator: what
/// "not granted" should tell someone to do about it depends on the host
/// (OBS's process, a Viewer's, a headless service's), so the raw numbers
/// cross here and the words are the host's to choose — the same division of
/// labour [`LlSenderStats`] draws for every other figure.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlThreadReservation {
    /// Non-zero if a reservation is in force. Zero means ordinary
    /// priority — because the platform has no such band, or because the
    /// kernel refused it — and every field below is zero too.
    pub granted: i32,
    /// How often the reservation assumes the thread wants CPU,
    /// microseconds. Zero on Linux, where scheduling is a fixed priority
    /// rather than a period.
    pub period_us: u32,
    /// CPU time reserved within each period, microseconds. Zero on Linux.
    pub computation_us: u32,
    /// Deadline by which that computation must complete, microseconds.
    /// Zero on Linux.
    pub constraint_us: u32,
    /// Linux: the `SCHED_FIFO` priority in force. `-1` when not
    /// applicable — not granted, or a platform with no such thing (every
    /// Mac this plugin runs on).
    pub fifo_priority: i32,
}

impl From<Option<ThreadReservation>> for LlThreadReservation {
    fn from(policy: Option<ThreadReservation>) -> Self {
        match policy {
            None => LlThreadReservation {
                fifo_priority: -1,
                ..LlThreadReservation::default()
            },
            Some(policy) => LlThreadReservation {
                granted: 1,
                period_us: (policy.period_ns / 1_000) as u32,
                computation_us: (policy.computation_ns / 1_000) as u32,
                constraint_us: (policy.constraint_ns / 1_000) as u32,
                fifo_priority: policy.fifo_priority.map_or(-1, i32::from),
            },
        }
    }
}

/// One frame buffer on loan from a sender's pool, and the token that owns
/// it.
///
/// `data` is **writable** and is `len` bytes of wire-native ST 2110-20
/// pixel groups — the exact bytes the packetizer will read. It is valid
/// until [`lunalux_sender_submit`] or [`lunalux_sender_frame_release`],
/// and never afterwards.
#[repr(C)]
#[derive(Debug)]
pub struct LlSenderFrame {
    /// The buffer to fill. Never null on an [`LL_OK`] return.
    pub data: *mut u8,
    /// Bytes behind `data` — one whole frame, always.
    pub len: usize,
    /// Bytes per packed scan row, repeated here so a fill loop needs only
    /// the frame it is holding.
    pub row_bytes: usize,
    /// Opaque; hand it back exactly once, to `submit` or to `release`.
    pub token: *mut c_void,
}

impl LlSenderFrame {
    /// The all-null value, which is what a failed or refused `acquire`
    /// must leave behind: a caller that ignores the return code still
    /// cannot write through a stale pointer.
    fn empty() -> Self {
        Self {
            data: std::ptr::null_mut(),
            len: 0,
            row_bytes: 0,
            token: std::ptr::null_mut(),
        }
    }
}

/// The three planes of one planar frame, lent to a host's
/// [`LlPlanarFill`] for the length of that call (OBS-11).
///
/// Every plane is full size — 4:4:4 — so each is `height` rows of `width`
/// native-endian 16-bit samples, at the codec boundary's full-range scaling
/// ([`LL_FRAMES_PLANAR_444`]). Rows are `strides[n]` bytes apart, which is
/// what the system gave rather than `width * 2`: a surface's rows are
/// padded, and writing at the arithmetic's stride shears the picture one
/// row at a time.
///
/// The planes are the frame the codec will read — on a Mac, the mapped
/// `IOSurface`s — and whatever the last frame left in them. Write every
/// sample of every row.
#[repr(C)]
#[derive(Debug)]
pub struct LlPlanarFrame {
    /// Y, Cb, Cr. Writable, and valid only until the fill function returns.
    pub planes: [*mut u8; 3],
    /// Bytes between the starts of two rows, per plane.
    pub strides: [usize; 3],
    /// Bytes behind each plane — `strides[n] * height` at least.
    pub lens: [usize; 3],
    /// Samples per row, in every plane.
    pub width: u32,
    /// Rows, in every plane.
    pub height: u32,
}

/// A host's function that writes one planar frame (OBS-11).
///
/// Called by [`lunalux_sender_fill_planar`] on the caller's own thread,
/// before that call returns, with `user` exactly as it was passed. Return
/// **zero** when the frame is written and should be sent; anything else
/// gives the frame back unsent, and `lunalux_sender_fill_planar` returns
/// that same value — so a host's reason for declining reaches the host's
/// own caller untranslated.
///
/// The frame's planes are valid only during the call. Do not keep them,
/// and do not call back into this sender from inside it.
pub type LlPlanarFill =
    Option<unsafe extern "C" fn(user: *mut c_void, frame: *const LlPlanarFrame) -> i32>;

/// A sender session's counters, flattened for C.
///
/// Chosen for the two questions a host's status line has to answer. *Is it
/// sending?* — `frames_sent`, `packets_sent`. *If something is wrong, whose
/// fault is it?* — the host's own producer (`frames_dropped_queue_full`,
/// `slots_skipped`), or this machine's ability to hold the pacing
/// (`packets_late`, `late_ns_max`, `drops_send_blocked`). The last three
/// are the sender-side honesty counters ADR 0008/0009 exist for, and P-06
/// is the reason they are worth a plugin printing rather than hiding: a
/// fanless Mac holds a 1080p60 flow for a while and then does not.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlSenderStats {
    /// Frames a producer handed over and this sender accepted.
    pub frames_submitted: u64,
    /// Frames fully packetized and handed to the TX thread.
    pub frames_sent: u64,
    /// Frames evicted from the submit queue to make room for a newer one:
    /// the producer is outrunning the media clock. Newest-wins.
    pub frames_dropped_queue_full: u64,
    /// Frame periods that went by with no frame to send. The media clock
    /// keeps its grid across one of these, so a receiver sees a missing
    /// frame rather than a rate change.
    pub slots_skipped: u64,
    /// Media datagrams handed to the TX thread.
    pub packets_queued: u64,
    /// Datagrams the TX thread actually handed to the kernel.
    pub packets_sent: u64,
    /// RTP payload bytes in those datagrams, headers excluded.
    pub payload_bytes: u64,
    /// Packets whose burst departed later than the pacing allows. The
    /// honesty counter: non-zero means this machine did not hold the grid.
    pub packets_late: u64,
    /// The worst single lateness seen, nanoseconds.
    pub late_ns_max: u64,
    /// Packets the kernel had no room for — a real drop, not a delay.
    pub drops_send_blocked: u64,

    /// Sample frames of audio the host handed over and this sender took.
    pub audio_frames_pushed: u64,
    /// Sample frames refused because the buffer was full — the host is
    /// ahead of the media clock. A block that would not fit is refused
    /// whole rather than half-written; see [`crate::audio`].
    pub audio_frames_dropped: u64,
    /// Sample frames of silence sent because the buffer was empty — the
    /// host is behind. Never a repeat of the last packet: concealment is a
    /// decision for whoever plays the audio.
    pub audio_frames_silence: u64,
    /// Samples outside the wire format's range, clamped to it. A host
    /// mixer's float legitimately exceeds ±1.0, and this is how often it
    /// did.
    pub audio_samples_clipped: u64,
    /// Sample frames waiting to be sent right now. **This is the delay
    /// between the host's audio and this sender's video**, in frames —
    /// divide by [`LlSenderInfo::audio_sample_rate`] for seconds. It is
    /// reported rather than left to be guessed at, because nothing else
    /// measures it: the two essences' RTP timestamps are stamped at send
    /// time, so a receiver's A/V skew figure cannot see this at all.
    pub audio_buffer_frames: u32,
    /// The fullest the buffer has been, in sample frames.
    pub audio_buffer_peak_frames: u32,

    /// Non-zero for a compressed sender, and the flag for reading the rest
    /// of this block; every field below is zero on an uncompressed one.
    pub compressed: i32,
    /// **Encode time per frame, mean, nanoseconds**, over the whole run —
    /// the number that says whether this machine can sustain the rate at
    /// all. [`lunalux_sender_take_interval`] gives it for the last
    /// interval alone, which is the one to act on.
    pub encode_mean_ns: u64,
    /// The worst single encode of the run, nanoseconds.
    pub encode_worst_ns: u64,
    /// Time per frame spent unpacking the host's pgroups into the planar
    /// samples a codec takes (ruling 8), mean, nanoseconds. The engine's
    /// own pixel format being paid for, reported beside the codec's time
    /// and never folded into it.
    pub unpack_mean_ns: u64,
    /// Frames the codec refused to encode. A health signal: something is
    /// wrong with the frame, the codec or the configuration.
    pub frames_dropped_encode: u64,

    /// Slots a compressed sender left empty because the frame for it came
    /// with less lead than its encode needs, and sent in the next slot,
    /// whole and on time (MV-25). Each one is a frame period of latency on
    /// the frame that moved. Zero on an uncompressed sender, which needs no
    /// lead.
    pub slots_deferred: u64,
    /// Frames the sender's thread took and placed on its grid — what the
    /// two figures below are means over (LAT-02).
    pub frames_taken: u64,
    /// **How long a frame waited in this sender's queue**, mean,
    /// nanoseconds (LAT-02): from the host handing it over to the sender's
    /// thread taking it. A host that hands over one frame a period, against
    /// a sender that sends one a slot, leaves whatever backlog there is
    /// where it is, so this is the queue's whole share of the latency.
    pub queue_wait_mean_ns: u64,
    /// Mean time from the sender taking a frame to the slot its first
    /// packet leaves in, nanoseconds (LAT-02; MV-22's lead). It holds a
    /// compressed sender's encode, and the wait for the slot after it.
    pub lead_mean_ns: u64,
    /// **How long before it departs a packet's sound leaves the audio
    /// buffer**, mean, nanoseconds (OBS-19). Sound pushed with
    /// [`lunalux_sender_audio_push`] leaves `audio_buffer_frames` *plus*
    /// this after it was pushed; a host lining its picture up with its
    /// sound needs both. Since LAT-03 each packet is built just before it
    /// leaves — a burst period ahead, 1 ms by default, so it leaves at or
    /// before its departure; it reaches the wire about 0.5 ms after it was
    /// built — where before it was built a frame period ahead, ~20 ms at
    /// 1080p60. Zero with no audio essence.
    pub audio_lead_mean_ns: u64,
    /// Frames a live take passed over for a newer one waiting behind them
    /// (LAT-03, [`LL_TAKE_LIVE`]): the picture the host has now went out
    /// instead. It includes the first sixteen frames, which a live take
    /// watches to place its grid rather than sends. Zero for a queued take.
    /// Not a fault: it is the host's timing against the slots, like
    /// `slots_skipped`.
    pub frames_superseded: u64,
}

/// What a compressed sender's encoder did in one interval (OBS-10) — the
/// figure a cumulative mean cannot give.
///
/// A run's mean hides the minute the machine got hot (C-08), and a host
/// that is going to refuse a rate its codec cannot sustain has to act on
/// *now*, not on the average since it started.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlCodecInterval {
    /// Frames encoded in the interval.
    pub frames: u64,
    /// Mean encode time over those frames, nanoseconds; zero if none.
    pub mean_ns: u64,
    /// The worst of them, nanoseconds.
    pub worst_ns: u64,
    /// Mean time spent unpacking the host's pgroups for the codec over the
    /// same interval, nanoseconds. The sender's thread does this and the
    /// encode one after the other, so **`mean_ns + unpack_mean_ns` against
    /// the frame period** is whether it is keeping up.
    pub unpack_mean_ns: u64,
}

/// The SDP a sender with this configuration **would** emit, without
/// opening a socket.
///
/// This is how a standing sender is advertised before anything has started
/// it: NMOS wants a transport file at registration, and a controller reads
/// it to decide what to route (ADR 0022). Two of the description's facts
/// are predictions rather than measurements — the address the flow will
/// leave from, read off the named interface, and what this machine's clock
/// says about itself right now — which is exactly why
/// [`lunalux_sender_sdp`] exists for a running sender and why that one is
/// the authority.
///
/// **`engine` is the clock this prediction is made on**, and passing the
/// one the sender will actually be opened on is the whole point of the
/// argument. PTP-02 left a note here saying that the day an FFI engine
/// gained a disciplined timebase, describing against a freshly-made system
/// clock would become the OBS-FIX-03 bug again — a prediction and an
/// authority deriving `ts-refclk` from two different clocks. OBS-05 gave
/// it one ([`lunalux_engine_new_on_host_clock`](crate::engine::
/// lunalux_engine_new_on_host_clock)), so this takes the engine and the
/// note is discharged.
///
/// Null `engine` predicts on the system clock — free-running, `localmac`
/// — which is the honest answer for a caller that has no engine and is
/// what every caller got before this argument existed.
///
/// Returns a string to free with `lunalux_string_free`, or null with the
/// reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `engine` must be null or a live handle from `lunalux_engine_new` /
/// `lunalux_engine_new_on_host_clock`. `config` must point to one readable
/// [`LlSenderConfig`] whose strings are null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_describe(
    engine: *const LlEngine,
    config: *const LlSenderConfig,
    essence: LlEssence,
) -> *mut c_char {
    if config.is_null() {
        null_arg("config");
        return std::ptr::null_mut();
    }
    // SAFETY: the caller contract — one readable config, borrowed for this
    // call only.
    let read = match unsafe { plan(&*config) } {
        Ok(read) => read,
        Err((code, message)) => {
            set_error(code, message);
            return std::ptr::null_mut();
        }
    };

    // The engine's own clock, read once, before the closure — so the
    // prediction and the sender that will run on this engine derive
    // `ts-refclk` from the same clock, which is what PTP-02's note asked
    // for. A null engine has no clock and gets the honest free-running
    // one.
    let quality = if engine.is_null() {
        SystemTimeBase::new().quality()
    } else {
        // SAFETY: the caller contract — null or a live engine handle,
        // borrowed for this call only.
        let engine = unsafe { &*engine };
        let guard = crate::engine::lock(engine.shared());
        guard.timebase().quality()
    };

    let described = guard::catch(|| {
        let origin = origin_address(&read.interface);
        let description = match &read.kind {
            Kind::Raw(config) => config.to_stream_description(origin, &quality),
            Kind::Coded { video, audio, .. } => combine(
                video.to_stream_description(origin, &quality),
                audio
                    .as_ref()
                    .map(|audio| audio.to_stream_description(origin, &quality)),
            ),
        };
        only(description, essence)
    });
    match described {
        Ok(Ok(text)) => {
            clear_error();
            into_c_string(text)
        }
        Ok(Err((code, message))) => {
            set_error(code, message);
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Open a sender and start its session.
///
/// The session begins on its media clock immediately and sends nothing
/// until frames arrive — a starved sender skips slots rather than slowing
/// down, which is what keeps its grid true while a host gets going.
///
/// On success writes a handle to `*out` and returns [`LL_OK`]; on failure
/// leaves `*out` null, returns [`LL_ERR_CONFIG`] (a geometry, rate or
/// address this sender cannot take) or [`LL_ERR_OPEN`] (the sockets would
/// not open: no such interface, the group was refused, permission denied),
/// and leaves the reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `engine` must be a live handle from `lunalux_engine_new`; `config` must
/// point to one readable [`LlSenderConfig`] whose strings are null or
/// NUL-terminated; `out` must point to writable storage for one pointer.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_open(
    engine: *mut LlEngine,
    config: *const LlSenderConfig,
    out: *mut *mut LlSender,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // Cleared first: a caller that ignores the return code must not find a
    // pointer from a previous call here.
    // SAFETY: checked non-null immediately above.
    unsafe { *out = std::ptr::null_mut() };
    if engine.is_null() {
        return null_arg("engine");
    }
    if config.is_null() {
        return null_arg("config");
    }

    // SAFETY: the caller contract — a live handle and one readable config,
    // both borrowed only for this call.
    let shared = unsafe { (*engine).shared() }.clone();
    let read = match unsafe { plan(&*config) } {
        Ok(read) => read,
        Err((code, message)) => return set_error(code, message),
    };

    let opened = match guard::catch(|| open(&shared, read)) {
        Ok(Ok(sender)) => sender,
        Ok(Err((code, message))) => return set_error(code, message),
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };

    clear_error();
    // SAFETY: `out` was checked non-null at the top of this function.
    unsafe { *out = Box::into_raw(Box::new(opened)) };
    LL_OK
}

/// What this sender is. Cannot fail on a live handle.
///
/// # Safety
///
/// `sender` must be a live handle from [`lunalux_sender_open`]; `out` must
/// point to writable storage for one [`LlSenderInfo`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_info(
    sender: *const LlSender,
    out: *mut LlSenderInfo,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness and,
    // for `out`, writability.
    let handle = unsafe { &*sender };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = handle.info };
    LL_OK
}

/// The SDP this running sender is emitting — the one to hand a receiver,
/// and the one to advertise.
///
/// The authority, as [`lunalux_sender_describe`] is not: the `o=` line
/// carries the address the flow really leaves from and the `ts-refclk`
/// what the clock really said when the session started.
///
/// Returns a string to free with `lunalux_string_free`, or null if the
/// handle is null.
///
/// # Safety
///
/// `sender` must be null or a live handle.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_sdp(
    sender: *const LlSender,
    essence: LlEssence,
) -> *mut c_char {
    if sender.is_null() {
        null_arg("sender");
        return std::ptr::null_mut();
    }
    // SAFETY: checked non-null; the caller guarantees the handle is live.
    let handle = unsafe { &*sender };
    let description = || match &handle.video {
        Video::Raw { sender, .. } => sender.stream_description().clone(),
        Video::Coded { sender, audio, .. } => combine(
            sender.description().clone(),
            audio
                .as_ref()
                .map(|audio| audio.stream_description().clone()),
        ),
    };
    match guard::catch(|| only(description(), essence)) {
        Ok(Ok(text)) => {
            clear_error();
            into_c_string(text)
        }
        Ok(Err((code, message))) => {
            set_error(code, message);
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Take a frame buffer to fill.
///
/// Returns [`LL_OK`] with `frame` filled, or [`LL_AGAIN`] with `frame`
/// zeroed when every buffer is still in flight. **`LL_AGAIN` is not an
/// error**: it is the producer running ahead of the media clock, and the
/// answer is to skip that frame rather than wait. Never blocks.
///
/// The buffer's contents are whatever the last frame left in it — the pool
/// recycles, it does not clear — so fill all `len` bytes.
///
/// Every [`LL_OK`] must be matched by exactly one [`lunalux_sender_submit`]
/// or one [`lunalux_sender_frame_release`].
///
/// # Safety
///
/// `sender` must be a live handle; `frame` must point to writable storage
/// for one [`LlSenderFrame`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_acquire(
    sender: *mut LlSender,
    frame: *mut LlSenderFrame,
) -> i32 {
    if frame.is_null() {
        return null_arg("frame");
    }
    // SAFETY: checked non-null immediately above. Zeroed first so a caller
    // that ignores the return code cannot write through a stale pointer.
    unsafe { *frame = LlSenderFrame::empty() };
    if sender.is_null() {
        return null_arg("sender");
    }

    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    if handle.info.planar != 0 {
        // Refused by name: the session would hand out nothing forever, and
        // a host would read that as a codec that never keeps up.
        return set_error(
            LL_ERR_CONFIG,
            "this sender takes planar frames — fill them with lunalux_sender_fill_planar",
        );
    }
    let taken = match guard::catch(|| match &handle.video {
        Video::Raw { sender, .. } => sender.acquire(),
        Video::Coded { sender, .. } => sender.acquire(),
    }) {
        Ok(taken) => taken,
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    let Some(buf) = taken else {
        clear_error();
        return LL_AGAIN;
    };

    // Box first, then take the pointer: `data` must point into the buffer
    // the token owns, not into a temporary that is about to move.
    let mut boxed = Box::new(buf);
    let window = boxed.fill_mut();
    let filled = LlSenderFrame {
        data: window.as_mut_ptr(),
        len: window.len(),
        row_bytes: handle.info.row_bytes,
        token: into_token(*boxed),
    };
    clear_error();
    // SAFETY: `frame` checked non-null at the top of this function.
    unsafe { *frame = filled };
    LL_OK
}

/// Hand a filled frame to the sender, and take the token back.
///
/// Never blocks and never fails on a live handle. [`LL_AGAIN`] means the
/// submit queue was full and the **oldest** queued frame was dropped to
/// make room for this one — newest-wins, because a live source that falls
/// behind should send the current picture rather than crawl through a
/// backlog. The frame was still accepted; the code is there so a host can
/// count what its own producer cost.
///
/// The frame is zeroed on return either way, so the natural C shape — one
/// exit path that submits — cannot submit twice.
///
/// # Safety
///
/// `sender` must be a live handle; `frame` must point to an
/// [`LlSenderFrame`] filled by [`lunalux_sender_acquire`] and not already
/// submitted or released.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_submit(
    sender: *mut LlSender,
    frame: *mut LlSenderFrame,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if frame.is_null() {
        return null_arg("frame");
    }
    // SAFETY: checked non-null; the caller guarantees this is a frame this
    // library filled.
    let token = unsafe { (*frame).token };
    if token.is_null() {
        return null_arg("frame.token");
    }
    // Cleared before the submit, so a double submit is a named refusal
    // rather than a double free: the second call finds a null token.
    // SAFETY: as above.
    unsafe { *frame = LlSenderFrame::empty() };

    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let delivered = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_sender_acquire`, handed back exactly once — the clear
        // above makes "exactly once" true even if C calls twice.
        let buf = unsafe { Box::from_raw(token.cast::<FrameBuf>()) };
        match &handle.video {
            Video::Raw { sender, .. } => sender.submit(*buf),
            Video::Coded {
                sender, submitted, ..
            } => {
                submitted.fetch_add(1, Ordering::Relaxed);
                sender.submit(*buf)
            }
        }
    });
    match delivered {
        Ok(Delivery::EvictedOldest) => {
            clear_error();
            LL_AGAIN
        }
        Ok(_) => {
            clear_error();
            LL_OK
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// Give a frame buffer back unsent.
///
/// For the path where a host acquired a buffer and then could not fill it.
/// Idempotent against a zeroed frame (a null token is a no-op), so the
/// natural C shape — release on every path out that did not submit — is
/// safe even when there was nothing to release.
///
/// # Safety
///
/// `frame` must be null, or point to an [`LlSenderFrame`] filled by
/// [`lunalux_sender_acquire`] and not already submitted or released. Its
/// `data` must not be written afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_frame_release(frame: *mut LlSenderFrame) {
    if frame.is_null() {
        return;
    }
    // SAFETY: checked non-null; the caller guarantees this is a frame this
    // library filled.
    let token = unsafe { (*frame).token };
    if token.is_null() {
        return;
    }
    // Cleared before the drop, so a double release is a no-op rather than a
    // double free.
    // SAFETY: as above.
    unsafe { *frame = LlSenderFrame::empty() };
    let _ = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_sender_acquire`, handed back exactly once — the clear
        // above makes "exactly once" true even if C calls twice.
        drop(unsafe { Box::from_raw(token.cast::<FrameBuf>()) });
    });
}

/// Write one planar frame and send it (OBS-11): the planar door a sender
/// opened with [`LL_FRAMES_PLANAR_444`] takes its frames through.
///
/// Takes a frame from the sender's pool, lends its three planes to `fill`
/// (see [`LlPlanarFill`] and [`LlPlanarFrame`]), and queues the frame for
/// the encoder if `fill` returned zero. On a Mac the planes are the
/// `IOSurface`s the codec is handed, mapped for exactly the length of the
/// call — nothing is copied after the host's own write, and no lock
/// outlives it.
///
/// Returns:
/// - [`LL_OK`] — the frame was written and queued. (A queue that was full
///   dropped its **oldest** frame to take this one, newest-wins; that is
///   counted in [`LlSenderStats::frames_dropped_queue_full`].)
/// - [`LL_AGAIN`] — every frame is still with the encoder. **Not an
///   error**: the host is ahead of the codec, and the answer is to drop
///   this picture and offer the next. `fill` was not called.
/// - whatever non-zero value `fill` returned, when it declined.
/// - [`LL_ERR_CONFIG`] on a sender that takes pgroups, which has no planar
///   frames to lend.
/// - [`LL_ERR_OPEN`] when the frame's surfaces would not map for writing —
///   a frame that is absent rather than late, which a host counts.
///
/// Never blocks beyond `fill` itself.
///
/// # Safety
///
/// `sender` must be a live handle; `fill` must be a function safe to call
/// with `user` on this thread.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_fill_planar(
    sender: *mut LlSender,
    fill: LlPlanarFill,
    user: *mut c_void,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    let Some(fill) = fill else {
        return null_arg("fill");
    };
    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let (
        Video::Coded {
            sender, submitted, ..
        },
        true,
    ) = (&handle.video, handle.info.planar != 0)
    else {
        return set_error(
            LL_ERR_CONFIG,
            "this sender takes pixel groups through lunalux_sender_acquire — open it with \
             `frames` = LL_FRAMES_PLANAR_444 (and a codec) to fill planar frames",
        );
    };

    let filled = guard::catch(|| {
        let Some(mut frame) = sender.acquire_planar() else {
            return Filled::NoFrame;
        };
        let (width, height) = (frame.geometry().width, frame.geometry().height);
        let mut answer = None;
        frame.write_planes(|planes, strides| {
            let [y, cb, cr] = planes;
            let lent = LlPlanarFrame {
                planes: [y.as_mut_ptr(), cb.as_mut_ptr(), cr.as_mut_ptr()],
                strides,
                lens: [y.len(), cb.len(), cr.len()],
                width,
                height,
            };
            // SAFETY: the caller contract — `fill` is safe to call with
            // `user` here. The planes it is lent are the mapped frame,
            // valid until this closure returns, which is after `fill`
            // does.
            answer = Some(unsafe { fill(user, &lent) });
        });
        match answer {
            // Dropping the frame on the two paths that do not send it is
            // what gives it back to the pool.
            None => Filled::Unmapped,
            Some(code) if code != LL_OK => Filled::Declined(code),
            Some(_) => {
                submitted.fetch_add(1, Ordering::Relaxed);
                sender.submit_planar(frame);
                Filled::Sent
            }
        }
    });
    match filled {
        Ok(Filled::Sent) => {
            clear_error();
            LL_OK
        }
        Ok(Filled::NoFrame) => {
            clear_error();
            LL_AGAIN
        }
        Ok(Filled::Declined(code)) => {
            clear_error();
            code
        }
        Ok(Filled::Unmapped) => set_error(
            LL_ERR_OPEN,
            "the frame's surfaces would not map for writing; nothing was sent",
        ),
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// What one [`lunalux_sender_fill_planar`] came to.
enum Filled {
    Sent,
    NoFrame,
    Declined(i32),
    Unmapped,
}

/// This session's counters as of now.
///
/// # Safety
///
/// `sender` must be a live handle; `out` must point to writable storage for
/// one [`LlSenderStats`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_stats(
    sender: *const LlSender,
    out: *mut LlSenderStats,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness and
    // writability.
    let handle = unsafe { &*sender };
    let stats = match guard::catch(|| {
        let mut stats = video_stats(&handle.video);
        let audio = handle
            .audio
            .as_ref()
            .map_or((0, 0, 0, 0, 0), |ring| ring.counters());
        let buffered = handle
            .audio
            .as_ref()
            .map_or(0, |ring| ring.buffered_frames() as u32);
        stats.audio_frames_pushed = audio.0;
        stats.audio_frames_dropped = audio.1;
        stats.audio_frames_silence = audio.2;
        stats.audio_samples_clipped = audio.3;
        stats.audio_buffer_frames = buffered;
        stats.audio_buffer_peak_frames = audio.4 as u32;
        stats
    }) {
        Ok(stats) => stats,
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = stats };
    LL_OK
}

/// Stop this sender and release it.
///
/// The frame in flight is finished rather than truncated and the packets
/// already queued are given time to depart, so this can take up to a frame
/// period — a stream that ends mid-frame is a damaged frame at the far end,
/// and ending cleanly is worth the millisecond. Null is a no-op.
///
/// # Safety
///
/// `sender` must be a handle from [`lunalux_sender_open`] that has not
/// already been freed, and must not be used afterwards. Any frame acquired
/// from it must have been submitted or released first.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_free(sender: *mut LlSender) {
    if sender.is_null() {
        return;
    }
    // SAFETY: the caller contract above — the pointer `lunalux_sender_open`
    // boxed, handed back exactly once.
    let owned = unsafe { Box::from_raw(sender) };
    let _ = guard::catch(|| stop(&owned));
    clear_error();
}

/// Stop this sender, release it, and say where its flows left off
/// (OBS-22) — [`lunalux_sender_free`] for a host that is about to start the
/// same stream again.
///
/// Written to `*out` once the sender has stopped, so nothing it sends
/// afterwards can make the record stale: hand it to the next sender's
/// [`LlSenderConfig::continue_from`] and its first packets carry on from
/// these. `out` null is exactly [`lunalux_sender_free`]; so is `sender`
/// null, which leaves `*out` zeroed.
///
/// # Safety
///
/// As [`lunalux_sender_free`]; `out` must be null or point to writable
/// storage for one [`LlSenderContinuity`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_finish(
    sender: *mut LlSender,
    out: *mut LlSenderContinuity,
) {
    if !out.is_null() {
        // SAFETY: checked non-null; the caller guarantees writability.
        unsafe { *out = LlSenderContinuity::default() };
    }
    if sender.is_null() {
        return;
    }
    // SAFETY: the caller contract — the pointer `lunalux_sender_open`
    // boxed, handed back exactly once.
    let owned = unsafe { Box::from_raw(sender) };
    let ended = guard::catch(|| {
        stop(&owned);
        ended_at(&owned)
    });
    if let (Ok(ended), false) = (ended, out.is_null()) {
        // SAFETY: checked non-null above.
        unsafe { *out = ended };
    }
    clear_error();
}

/// Stop every session behind a handle, joining their threads.
fn stop(owned: &LlSender) {
    let mut engine = lock(&owned.engine);
    match &owned.video {
        Video::Raw { session, .. } => {
            engine.stop_sender(*session);
        }
        Video::Coded { sender, audio, .. } => {
            engine.stop_coded_sender(sender.id());
            if let Some(audio) = audio {
                engine.stop_sender(audio.id());
            }
        }
    }
}

/// Where a stopped handle's flows left off.
fn ended_at(owned: &LlSender) -> LlSenderContinuity {
    let (video, audio) = match &owned.video {
        Video::Raw { sender, .. } => (sender.video_continuity(), sender.audio_continuity()),
        Video::Coded { sender, audio, .. } => (
            Some(sender.continuity()),
            audio.as_ref().and_then(|audio| audio.audio_continuity()),
        ),
    };
    LlSenderContinuity {
        video: i32::from(video.is_some()),
        video_next_sequence: video.map_or(0, |v| v.next_sequence),
        video_source_port: video.map_or(0, |v| v.source_port),
        audio_source_port: audio.map_or(0, |a| a.source_port),
        audio: i32::from(audio.is_some()),
        audio_next_sequence: audio.map_or(0, |a| a.next_sequence as u16),
    }
}

/// What this compressed sender's encoder did **since the last call**, and
/// the start of the next interval (OBS-10).
///
/// For one periodic caller only — a host's once-a-second tick. Two
/// callers would each see part of every interval and neither would see it
/// whole. This is the figure to judge a codec's ability to keep up by: if
/// [`LlCodecInterval::mean_ns`] plus [`LlCodecInterval::unpack_mean_ns`]
/// is more than a frame period, the sender's thread is not sustaining the
/// rate and frames are being skipped to hide it.
///
/// Returns [`LL_OK`], or [`LL_ERR_CONFIG`] on an uncompressed sender, which
/// encodes nothing.
///
/// # Safety
///
/// `sender` must be a live handle; `out` must point to writable storage for
/// one [`LlCodecInterval`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_take_interval(
    sender: *const LlSender,
    out: *mut LlCodecInterval,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness and
    // writability.
    let handle = unsafe { &*sender };
    let Video::Coded { sender, .. } = &handle.video else {
        return set_error(
            LL_ERR_CONFIG,
            "this sender is uncompressed and encodes nothing — name a `codec` to open a \
             compressed one",
        );
    };
    let interval = match guard::catch(|| sender.take_interval()) {
        Ok(interval) => LlCodecInterval {
            frames: interval.encode.count,
            mean_ns: interval.encode.mean_ns,
            worst_ns: interval.encode.worst_ns,
            unpack_mean_ns: interval.unpack.mean_ns,
        },
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = interval };
    LL_OK
}

/// Hand this sender a block of the host's audio.
///
/// `samples` is **channel-interleaved 32-bit float**, `frames ×
/// LlSenderInfo::audio_channels` values long, nominally in ±1.0. A host
/// with planar audio interleaves it first, or asks its own pipeline for
/// interleaved — which is one call in OBS and is what the plugin does.
///
/// Returns [`LL_OK`] when the block was taken, [`LL_AGAIN`] when the
/// buffer had no room for the whole of it and it was **refused whole**
/// (half a block is a click in the middle of somebody's sentence), and
/// [`LL_ERR_CONFIG`] on a sender with no audio essence.
///
/// **Never blocks**, which is what makes it safe to call from a host's
/// audio callback — a callback that waits stalls the host's whole audio
/// pipeline. Nothing here allocates or takes a lock either.
///
/// Samples outside the wire format's range are clamped to it and counted
/// in [`LlSenderStats::audio_samples_clipped`]. That decision is made here
/// rather than deeper down, deliberately: see the crate's `audio` module
/// docs.
///
/// # Safety
///
/// `sender` must be a live handle; `samples` must point to at least
/// `frames × channels` readable `float`s.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_audio_push(
    sender: *mut LlSender,
    samples: *const f32,
    frames: u32,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if samples.is_null() {
        return null_arg("samples");
    }
    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let Some(ring) = handle.audio.as_ref() else {
        return set_error(
            LL_ERR_CONFIG,
            "this sender has no audio essence — give it an `audio_destination` to open one",
        );
    };
    if frames == 0 {
        clear_error();
        return LL_OK;
    }

    let count = frames as usize * ring.channels();
    // SAFETY: the caller contract above — `frames × channels` readable
    // floats, borrowed only for this call.
    let block = unsafe { std::slice::from_raw_parts(samples, count) };
    match guard::catch(|| ring.push(block, frames as usize)) {
        Ok(true) => {
            clear_error();
            LL_OK
        }
        Ok(false) => {
            clear_error();
            LL_AGAIN
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

// ------------------------------------------------------------------ helpers

/// This handle's video counters, flattened; the audio ring's are added by
/// the caller.
fn video_stats(video: &Video) -> LlSenderStats {
    match video {
        Video::Raw { sender, .. } => {
            let snapshot = sender.stats();
            LlSenderStats {
                frames_submitted: snapshot.frames_submitted,
                frames_sent: snapshot.frames_sent,
                frames_dropped_queue_full: snapshot.frames_dropped_queue_full,
                slots_skipped: snapshot.slots_skipped,
                packets_queued: snapshot.packets_queued,
                packets_sent: snapshot.tx.packets,
                payload_bytes: snapshot.payload_bytes,
                packets_late: snapshot.tx.packets_late,
                late_ns_max: snapshot.tx.late_ns_max,
                drops_send_blocked: snapshot.tx.drops_send_blocked,
                audio_lead_mean_ns: audio_lead(&sender.handover()),
                frames_superseded: snapshot.frames_superseded,
                ..taken(sender.handover())
            }
        }
        Video::Coded {
            sender,
            audio,
            submitted,
        } => {
            let snapshot = sender.stats();
            LlSenderStats {
                frames_submitted: submitted.load(Ordering::Relaxed),
                frames_sent: snapshot.frames_sent,
                frames_dropped_queue_full: snapshot.frames_dropped_queue_full,
                slots_skipped: snapshot.slots_skipped,
                packets_queued: snapshot.packets_queued,
                packets_sent: snapshot.tx.packets,
                // Coded payload, the -22 payload header excluded, as the
                // raw figure excludes the -20 one.
                payload_bytes: snapshot.coded_bytes,
                packets_late: snapshot.tx.packets_late,
                late_ns_max: snapshot.tx.late_ns_max,
                drops_send_blocked: snapshot.tx.drops_send_blocked,
                compressed: 1,
                encode_mean_ns: snapshot.encode.mean_ns,
                encode_worst_ns: snapshot.encode.worst_ns,
                unpack_mean_ns: snapshot.unpack.mean_ns,
                frames_dropped_encode: snapshot.frames_dropped_encode,
                slots_deferred: snapshot.slots_deferred,
                audio_lead_mean_ns: audio.as_ref().map_or(0, |a| audio_lead(&a.handover())),
                frames_superseded: snapshot.frames_superseded,
                ..taken(sender.handover())
            }
        }
    }
}

/// OBS-19: the mean audio lead out of the hand-over record of the session
/// that carries the sound.
fn audio_lead(handover: &lunalux_stream::HandOverSnapshot) -> u64 {
    handover
        .audio_lead_ns_total
        .checked_div(handover.audio_packets)
        .unwrap_or(0)
}

/// The LAT-02 figures, out of a sender's MV-22 hand-over record.
fn taken(handover: lunalux_stream::HandOverSnapshot) -> LlSenderStats {
    LlSenderStats {
        frames_taken: handover.frames,
        queue_wait_mean_ns: handover
            .queued_ns_total
            .checked_div(handover.frames)
            .unwrap_or(0),
        lead_mean_ns: handover
            .lead_ns_total
            .checked_div(handover.frames)
            .unwrap_or(0),
        ..LlSenderStats::default()
    }
}

/// A compressed picture's description with its sound's media section
/// beside it: one file, two `m=` lines, exactly the shape an uncompressed
/// sender's single session describes itself in.
///
/// Nothing is rewritten. The picture's session-level lines (`o=`, `s=`)
/// stand for the file, and each media section carries its own `c=`,
/// `a=source-filter`, `a=ts-refclk` and `a=mediaclk` — which is also what
/// lets [`only`] cut either essence out as a complete file of its own.
fn combine(mut video: StreamDescription, audio: Option<StreamDescription>) -> StreamDescription {
    if let Some(audio) = audio {
        video.media.extend(
            audio
                .media
                .into_iter()
                .filter(|media| media.media_type == MediaType::Audio),
        );
    }
    video
}

/// One essence's description as SDP text.
///
/// [`LlEssence::All`] is the description as it stands. The other two keep
/// only their own `m=` section — which is a complete and valid description
/// on its own, because every LunaLux sender writes its `c=`,
/// `a=source-filter`, `a=rtcp`, `a=ts-refclk` and `a=mediaclk` at the
/// *media* level rather than the session level. Nothing is rewritten; a
/// section is either there or it is not.
fn only(
    mut description: lunalux_sdp::model::StreamDescription,
    essence: LlEssence,
) -> Result<String, (i32, String)> {
    let wanted = match essence {
        LlEssence::All => return Ok(description.to_sdp_string()),
        LlEssence::Video => MediaType::Video,
        LlEssence::Audio => MediaType::Audio,
    };
    description.media.retain(|media| media.media_type == wanted);
    if description.media.is_empty() {
        return Err((
            LL_ERR_CONFIG,
            format!(
                "this sender carries no {} essence",
                match essence {
                    LlEssence::Audio => "audio",
                    _ => "video",
                }
            ),
        ));
    }
    Ok(description.to_sdp_string())
}

/// A configuration read across the wall, with the interface kept beside it
/// because both the SDP's origin address and the session need it.
struct Planned {
    kind: Kind,
    interface: InterfaceSelector,
    /// `config.audio_ring_ms`, resolved to the engine's default when the
    /// host asked for zero. Carried apart from `kind` because the ring is
    /// built in [`open_raw`]/[`open_coded`] from the audio *format*, not
    /// from a `SenderConfig` field — see [`audio_ring`].
    audio_ring_ms: usize,
}

/// What kind of sender a configuration asked for.
enum Kind {
    Raw(SenderConfig),
    /// A compressed picture, its sound as an audio-only session, and the
    /// plugin that will encode it.
    Coded {
        video: Box<CodedSenderConfig>,
        audio: Option<Box<SenderConfig>>,
        plugin: CodecPlugin,
    },
}

/// Read one [`LlSenderConfig`] into a `SenderConfig`, refusing anything
/// `lunalux-stream` would refuse and naming the field at fault.
///
/// # Safety
///
/// `config`'s strings must be null or NUL-terminated C strings that outlive
/// the call.
unsafe fn plan(config: &LlSenderConfig) -> Result<Planned, (i32, String)> {
    if config.destination.is_null() {
        return Err((
            LL_ERR_CONFIG,
            "say where this sender sends (`destination`), as address:port".to_string(),
        ));
    }
    // SAFETY: the caller contract — NUL-terminated, borrowed for this call.
    let destination = unsafe { CStr::from_ptr(config.destination) }
        .to_str()
        .map_err(|_| {
            (
                LL_ERR_CONFIG,
                "the destination is not valid UTF-8".to_string(),
            )
        })?
        .trim();
    let destination = SocketAddrV4::from_str(destination).map_err(|_| {
        (
            LL_ERR_CONFIG,
            format!("`{destination}` is not an address:port — try 239.21.10.9:5004"),
        )
    })?;

    // SAFETY: as above; `interface_selector` states the same contract.
    let interface = unsafe { interface_selector(config.interface) }
        .map_err(|code| (code, "the interface name is not valid UTF-8".to_string()))?;

    let format = VideoFormat::ycbcr422_10(Colorimetry::from(config.colorimetry));
    let mut planned = SenderConfig::new(
        destination,
        format,
        config.width,
        config.height,
        Rational::new(config.fps_num, config.fps_den),
    )
    .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
    .with_interface(interface.clone())
    // Whose clock this sender free-runs on, resolved *here* rather than
    // left to the engine. The engine fills it in when it opens a session,
    // which is enough for a sender that is running — but a standing NMOS
    // sender is advertised by `lunalux_sender_describe`, which never opens
    // one, and a transport file with no `a=ts-refclk` is refused outright
    // by receivers that mandate the line (OBS-FIX-03: a Blackmagic
    // converter 400s the IS-05 patch). Resolving it on this path is also
    // what makes the prediction and the authority agree.
    .with_local_mac(host_clock_identity(&interface))
    .with_multicast_loop(config.multicast_loop != 0);
    if config.ttl != 0 {
        planned = planned.with_ttl(config.ttl);
    }
    if !config.name.is_null() {
        // SAFETY: the caller contract — null or NUL-terminated.
        let name = unsafe { CStr::from_ptr(config.name) }
            .to_str()
            .map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    "the sender name is not valid UTF-8".to_string(),
                )
            })?
            .trim();
        if !name.is_empty() {
            planned = planned.with_name(name);
        }
    }
    // The audio essence, when one is asked for. Everything about it is
    // fixed except where it goes and how wide it is — see
    // `LlSenderConfig::audio_channels` on why there is no format field.
    if !config.audio_destination.is_null() {
        // SAFETY: the caller contract — null or NUL-terminated.
        let text = unsafe { CStr::from_ptr(config.audio_destination) }
            .to_str()
            .map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    "the audio destination is not valid UTF-8".to_string(),
                )
            })?
            .trim();
        if !text.is_empty() {
            let destination = SocketAddrV4::from_str(text).map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    format!("`{text}` is not an audio address:port — try 239.21.10.9:5006"),
                )
            })?;
            let channels = if config.audio_channels == 0 {
                2
            } else {
                config.audio_channels
            };
            let format = AudioFormat::new(SampleFormat::L24, AUDIO_SAMPLE_RATE, channels)
                .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
            let mut audio = AudioConfig::new(destination).with_format(format);
            if config.audio_packet_time_us != 0 {
                audio = audio.with_ptime_ns(u64::from(config.audio_packet_time_us) * 1_000);
            }
            // Refused here rather than at session start, so a bad channel
            // count names itself instead of arriving as a packetize error.
            audio
                .samples_per_packet()
                .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
            planned = planned.with_audio(audio);
        }
    }

    // OBS-22: each flow goes on from where an earlier sender left it.
    if !config.continue_from.is_null() {
        // SAFETY: the caller contract — null or one readable record.
        let from = unsafe { *config.continue_from };
        if from.video != 0 {
            planned.continues = Some(Continuity {
                next_sequence: from.video_next_sequence,
                source_port: from.video_source_port,
            });
        }
        if from.audio != 0 {
            if let Some(audio) = planned.audio.take() {
                planned.audio = Some(audio.continuing(Some(Continuity {
                    next_sequence: u32::from(from.audio_next_sequence),
                    source_port: from.audio_source_port,
                })));
            }
        }
    }

    let audio_ring_ms = if config.audio_ring_ms == 0 {
        crate::audio::AUDIO_RING_MS
    } else {
        config.audio_ring_ms as usize
    };

    // OBS-17: the sound alone. The same audio session a tone sender runs
    // (`SenderConfig::audio_only`), named, bound and clocked as the full
    // sender would have been, so switching the picture off changes what is
    // carried and nothing about how or where.
    if config.audio_only != 0 {
        let Some(audio) = planned.audio.clone() else {
            return Err((
                LL_ERR_CONFIG,
                "an audio-only sender needs somewhere to send its audio \
                 (`audio_destination`)"
                    .to_string(),
            ));
        };
        let only = SenderConfig::audio_only(audio)
            .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
            .with_name(planned.name.clone())
            .with_interface(interface.clone())
            .with_ttl(planned.ttl)
            .with_multicast_loop(planned.multicast_loop)
            .with_local_mac(planned.local_mac);
        return Ok(Planned {
            kind: Kind::Raw(only),
            interface,
            audio_ring_ms,
        });
    }

    // OBS-15: a host's own choice of how deep a stall on its side this
    // sender should absorb before it starts dropping the newest frame in
    // favour of an older one it already queued. Zero keeps the engine's own
    // default (`SenderConfig::new`'s pool of 5, queue of 3) untouched. The
    // pool is sized two frames deeper than the queue either way — the same
    // margin the default keeps, and what `validate` requires.
    if config.frame_queue_frames != 0 {
        let queue = config.frame_queue_frames as usize;
        planned = planned.with_frame_buffers(queue + 2, queue);
    }

    if config.payload_budget != 0 {
        let budget = config.payload_budget as usize;
        check_budget_against_mtu(budget, &interface)?;
        // TR-05's scaling, shared with the pattern tool and the wall (N-20).
        planned = planned.with_scaled_payload_budget(budget);
    }

    planned = planned.with_take(match config.take {
        LL_TAKE_QUEUED => TakeMode::Queued,
        LL_TAKE_LIVE => TakeMode::Live,
        other => {
            return Err((
                LL_ERR_CONFIG,
                format!(
                    "`take` = {other} is not a take this sender knows — \
                     {LL_TAKE_QUEUED} is queued, {LL_TAKE_LIVE} live"
                ),
            ))
        }
    });

    let planar = match config.frames {
        LL_FRAMES_PGROUPS => false,
        LL_FRAMES_PLANAR_444 => true,
        other => {
            return Err((
                LL_ERR_CONFIG,
                format!(
                    "`frames` = {other} is not a frame shape this sender knows — \
                     {LL_FRAMES_PGROUPS} is pixel groups, {LL_FRAMES_PLANAR_444} planar 4:4:4"
                ),
            ))
        }
    };

    // SAFETY: the caller contract — null or NUL-terminated.
    let kind = match unsafe { codec_name(config.codec) }? {
        None if planar => {
            return Err((
                LL_ERR_CONFIG,
                "planar frames are for a compressed sender — an uncompressed one sends ST \
                 2110-20 pixel groups; name a `codec`, or leave `frames` at zero"
                    .to_string(),
            ))
        }
        None => Kind::Raw(planned),
        Some(name) => {
            // SAFETY: the caller contract — null or NUL-terminated.
            let dir = unsafe { codec::directory(config.codec_dir) }?;
            let plugin = codec::resolve(&name, dir.as_deref(), Wanted::Encode)?;
            let (video, audio) = compressed(planned, &plugin, config.bpp_x1000, planar)?;
            Kind::Coded {
                video: Box::new(video),
                audio: audio.map(Box::new),
                plugin,
            }
        }
    };

    Ok(Planned {
        kind,
        interface,
        audio_ring_ms,
    })
}

/// The codec a configuration names, or `None` for uncompressed.
///
/// # Safety
///
/// `codec` must be null or a NUL-terminated C string.
unsafe fn codec_name(codec: *const c_char) -> Result<Option<String>, (i32, String)> {
    if codec.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller contract above.
    let text = unsafe { CStr::from_ptr(codec) }
        .to_str()
        .map_err(|_| {
            (
                LL_ERR_CONFIG,
                "the codec name is not valid UTF-8".to_string(),
            )
        })?
        .trim();
    if text.is_empty() || text.eq_ignore_ascii_case("raw") {
        return Ok(None);
    }
    Ok(Some(text.to_string()))
}

/// The same sender, compressed: a picture configuration for the engine's
/// `CodedSenderSession` and, when the raw plan carried sound, an
/// audio-only session for it.
///
/// Everything the raw plan decided — name, interface, TTL, loopback, the
/// clock identity — is carried across rather than decided again, so the
/// two kinds of sender cannot disagree about any of it.
fn compressed(
    raw: SenderConfig,
    plugin: &CodecPlugin,
    bpp_x1000: u32,
    planar: bool,
) -> Result<(CodedSenderConfig, Option<SenderConfig>), (i32, String)> {
    let mut video = CodedSenderConfig::new(
        raw.destination,
        plugin.info().media_subtype.clone(),
        raw.format,
        raw.width,
        raw.height,
        raw.frame_rate,
    )
    .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
    video.name = raw.name.clone();
    video.interface = raw.interface.clone();
    video.ttl = raw.ttl;
    video.multicast_loop = raw.multicast_loop;
    video.local_mac = raw.local_mac;
    // OBS-15: a host's own frame-buffer sizing, carried the same way as
    // everything else in this list — decided once, on the raw plan, so a
    // compressed sender cannot disagree with what an uncompressed one
    // would have used.
    video.frame_pool_frames = raw.frame_pool_frames;
    video.frame_queue_capacity = raw.frame_queue_capacity;
    // OBS-18: the budget, and the packet buffers that follow it.
    video.payload_budget = raw.payload_budget;
    video.packet_pool_buffers = raw.packet_pool_buffers;
    video.packet_buffer_bytes = raw.packet_buffer_bytes;
    video.packet_queue_capacity = raw.packet_queue_capacity;
    // LAT-03: the take, decided on the raw plan like everything above.
    video.take = raw.take;
    // OBS-22: where an earlier sender's picture left off.
    video.continues = raw.continues;
    // ADR 0026 decision 4: the codec carries 4:4:4, never 4:2:0. The host's
    // frames are 4:2:2 pgroups; ruling 1 keeps those two questions apart,
    // and the session converts between them.
    video.chroma = Chroma::Yuv444;
    video.depth = Depth::Ten;
    // OBS-11: a host that writes 4:4:4 itself hands the codec exactly what
    // it is configured for, so the frames can be surfaces and nothing
    // converts — MV-02's two lines, said here for a C host.
    if planar {
        video.producer = ProducerFrames::Planar {
            chroma: Chroma::Yuv444,
        };
    }
    if bpp_x1000 != 0 {
        video.bpp_x1000 = bpp_x1000;
    }
    // One timeline for the picture and the sound — see the module docs.
    video.rtp_from_clock = true;

    let audio = match raw.audio.clone() {
        None => None,
        Some(essence) => Some(
            SenderConfig::audio_only(essence)
                .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
                .with_name(format!("{} audio", raw.name))
                .with_interface(raw.interface.clone())
                .with_ttl(raw.ttl)
                .with_multicast_loop(raw.multicast_loop)
                .with_local_mac(raw.local_mac)
                .with_rtp_from_clock(true),
        ),
    };
    Ok((video, audio))
}

/// Refuse a budget whose datagrams the media interface cannot carry.
/// An interface that cannot be found, or whose MTU is unknown, is not
/// refused here: the session says so when it opens.
fn check_budget_against_mtu(
    budget: usize,
    interface: &InterfaceSelector,
) -> Result<(), (i32, String)> {
    let Ok(interfaces) = lunalux_net::list_interfaces() else {
        return Ok(());
    };
    let found = match interface {
        InterfaceSelector::Name(name) => interfaces.into_iter().find(|i| &i.name == name),
        InterfaceSelector::Address(addr) => interfaces.into_iter().find(|i| i.ipv4.contains(addr)),
        InterfaceSelector::Default | InterfaceSelector::Index(_) => {
            let Some(name) = crate::receiver::resolve_media_interface() else {
                return Ok(());
            };
            interfaces.into_iter().find(|i| i.name == name)
        }
    };
    let Some((name, mtu)) = found.and_then(|i| i.mtu.map(|m| (i.name, m))) else {
        return Ok(());
    };
    let overhead = st2110_core::rtp::FIXED_HEADER_LEN + 20 + 8;
    let datagram = budget + overhead;
    if datagram <= mtu as usize {
        return Ok(());
    }
    Err((
        LL_ERR_CONFIG,
        format!(
            "a payload budget of {budget} puts {datagram}-byte packets on {name}, whose MTU is \
             {mtu}: set the MTU in the system's network settings, or use standard packets"
        ),
    ))
}

/// The fallible body of [`lunalux_sender_open`], in ordinary Rust.
fn open(shared: &SharedEngine, read: Planned) -> Result<LlSender, (i32, String)> {
    let audio_ring_ms = read.audio_ring_ms;
    match read.kind {
        Kind::Raw(config) => open_raw(shared, config, audio_ring_ms),
        Kind::Coded {
            video,
            audio,
            plugin,
        } => open_coded(
            shared,
            *video,
            audio.map(|audio| *audio),
            &plugin,
            audio_ring_ms,
        ),
    }
}

/// The ring between a host's audio callback and a session, when there is
/// audio, and the source the session pulls from.
///
/// Created before the session and handed the other end of it: a sender
/// with an audio essence emits from the first packet, and what it emits
/// until the host pushes anything is silence — `lunalux-stream`'s own rule,
/// deliberately a real stream rather than an absent one.
fn audio_ring(
    format: Option<AudioFormat>,
    ring_ms: usize,
) -> (Option<Arc<AudioRing>>, Box<dyn lunalux_stream::AudioSource>) {
    let ring = format.map(|format| AudioRing::new(&format, ring_ms));
    let source: Box<dyn lunalux_stream::AudioSource> = match &ring {
        Some(ring) => Box::new(RingSource::new(Arc::clone(ring))),
        None => Box::new(lunalux_stream::Silence),
    };
    (ring, source)
}

fn open_raw(
    shared: &SharedEngine,
    config: SenderConfig,
    audio_ring_ms: usize,
) -> Result<LlSender, (i32, String)> {
    let audio_format = config.audio.as_ref().map(|audio| audio.format);
    let mut info = LlSenderInfo {
        width: config.width,
        height: config.height,
        fps_num: config.frame_rate.num,
        fps_den: config.frame_rate.den,
        frame_bytes: config.frame_bytes(),
        row_bytes: config
            .format
            .row_bytes(config.width)
            .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?,
        rtcp_port: config.rtcp_port.unwrap_or(0),
        audio_channels: audio_format.map_or(0, |format| format.channels),
        audio_sample_rate: audio_format.map_or(0, |format| format.sample_rate),
        compressed: 0,
        planar: 0,
        surface_path: 0,
        realtime: LlThreadReservation::default(),
    };

    let (ring, source) = audio_ring(audio_format, audio_ring_ms);
    let sender = lock(shared)
        .add_sender_with_audio(config, source)
        .map_err(|e| (LL_ERR_OPEN, e.to_string()))?;
    info.realtime = sender.thread_policy().into();
    Ok(LlSender {
        engine: shared.clone(),
        video: Video::Raw {
            session: sender.id(),
            sender: Box::new(sender),
        },
        info,
        audio: ring,
    })
}

fn open_coded(
    shared: &SharedEngine,
    video: CodedSenderConfig,
    audio: Option<SenderConfig>,
    plugin: &CodecPlugin,
    audio_ring_ms: usize,
) -> Result<LlSender, (i32, String)> {
    let audio_format = audio
        .as_ref()
        .and_then(|config| config.audio.as_ref())
        .map(|essence| essence.format);
    let planar = matches!(video.producer, ProducerFrames::Planar { .. });
    let row_bytes = video
        .format
        .row_bytes(video.width)
        .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
    let mut info = LlSenderInfo {
        width: video.width,
        height: video.height,
        fps_num: video.frame_rate.num,
        fps_den: video.frame_rate.den,
        // A planar sender has no pgroup buffer, and a size for one would
        // invite a host to fill it.
        frame_bytes: if planar { 0 } else { video.frame_bytes() },
        row_bytes: if planar { 0 } else { row_bytes },
        // The compressed session sends no Sender Reports of its own.
        rtcp_port: 0,
        audio_channels: audio_format.map_or(0, |format| format.channels),
        audio_sample_rate: audio_format.map_or(0, |format| format.sample_rate),
        compressed: 1,
        planar: i32::from(planar),
        // Read from the running session below — the system decides.
        surface_path: 0,
        realtime: LlThreadReservation::default(),
    };

    let (ring, source) = audio_ring(audio_format, audio_ring_ms);
    let mut engine = lock(shared);
    let picture = engine
        .add_coded_sender(video, plugin)
        .map_err(|e| match e {
            // The codec's own refusal, in its own words: a geometry, a chroma
            // or a depth it will not take.
            StreamError::Codec { .. } => (LL_ERR_CODEC, e.to_string()),
            _ => (LL_ERR_OPEN, e.to_string()),
        })?;
    let sound = match audio {
        None => None,
        Some(config) => match engine.add_sender_with_audio(config, source) {
            Ok(sound) => Some(Box::new(sound)),
            Err(e) => {
                // All or nothing: a picture left running with nowhere for
                // its handle to go would be a stream nobody can stop.
                engine.stop_coded_sender(picture.id());
                return Err((LL_ERR_OPEN, format!("the sound would not start: {e}")));
            }
        },
    };
    drop(engine);
    info.surface_path = i32::from(picture.surface_path());
    info.realtime = picture.thread_policy().into();
    Ok(LlSender {
        engine: shared.clone(),
        video: Video::Coded {
            sender: Box::new(picture),
            audio: sound,
            submitted: AtomicU64::new(0),
        },
        info,
        audio: ring,
    })
}

/// The address a described sender's `o=` line will carry.
///
/// Read off the named interface, exactly as Bench predicts its own standing
/// senders' descriptions (`pattern_sender::registration`). Unspecified when
/// there is no such interface or it has no address — an honest `0.0.0.0`
/// rather than a guess at which of this machine's addresses is meant.
fn origin_address(interface: &InterfaceSelector) -> Ipv4Addr {
    match interface {
        InterfaceSelector::Address(address) => *address,
        InterfaceSelector::Name(name) => lunalux_net::find_interface(name)
            .ok()
            .flatten()
            .and_then(|found| found.primary_ipv4())
            .unwrap_or(Ipv4Addr::UNSPECIFIED),
        _ => Ipv4Addr::UNSPECIFIED,
    }
}

impl From<LlColorimetry> for Colorimetry {
    fn from(value: LlColorimetry) -> Self {
        match value {
            LlColorimetry::Unspecified => Colorimetry::Unspecified,
            LlColorimetry::Bt601 => Colorimetry::Bt601,
            LlColorimetry::Bt709 => Colorimetry::Bt709,
            LlColorimetry::Bt2020 => Colorimetry::Bt2020,
            LlColorimetry::Bt2100 => Colorimetry::Bt2100,
        }
    }
}
