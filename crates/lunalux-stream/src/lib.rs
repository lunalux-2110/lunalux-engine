//! The engine proper: sessions.
//!
//! Composes `lunalux-net` + `st2110-core` + `lunalux-timebase` + `lunalux-sdp`
//! into receiver sessions ("give me this stream as frames") and, from M4,
//! sender sessions — as many at once as system resources allow. Frame
//! delivery contract: `../lunalux-meta/interfaces/frame-model.md`. Goal doc:
//! `../lunalux-meta/goals/lunalux-stream.md`.
//!
//! # The receive path, end to end
//!
//! ```text
//!   StreamDescription (SDP)
//!        │  ReceiverConfig::from_stream_description  — declines what it cannot receive
//!        ▼
//!   Engine::add_receiver ──▶ RxSocket + BufferPool + RX thread   (lunalux-net)
//!        │                             │
//!        │                             ▼  RxPacket
//!        └────────────────▶ session thread ──▶ FrameSender ─▶ Receiver::frames()
//!                              │                                 (VideoFrame)
//!                              ├ rtp / srd parse       (st2110-core)
//!                              ├ FrameAssembler        (st2110-core: lifecycle, loss)
//!                              ├ Depacketizer          (st2110-core: pixels)
//!                              ├ FramePool             (pooled frame buffers)
//!                              └ SessionStats          (counters, no silent drops)
//! ```
//!
//! ```no_run
//! use std::sync::Arc;
//! use std::time::Duration;
//! use lunalux_stream::{Engine, ReceiverConfig};
//! use lunalux_timebase::{SystemTimeBase, TimeBase};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let sdp = lunalux_sdp::parse(&std::fs::read_to_string("stream.sdp")?)?;
//! let config = ReceiverConfig::from_stream_description(&sdp.description)?;
//!
//! let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
//! let mut engine = Engine::new(timebase);
//! let receiver = engine.add_receiver(config)?;
//!
//! while let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(100)) {
//!     // Wire-native 4:2:2 10-bit pgroups: convert on the GPU (ADR 0004).
//!     println!("frame {} {}x{} {}", frame.index, frame.width, frame.height, frame.integrity);
//! }                                    // frame dropped -> buffer recycled
//! println!("{:#?}", receiver.stats());
//! engine.shutdown();
//! # Ok(())
//! # }
//! ```
//!
//! # The send path, end to end (M4-02)
//!
//! ```text
//!   SenderConfig  ──▶ Engine::add_sender ──▶ TxSocket ×2 + BufferPool + TX thread
//!        │                    │                            (lunalux-net: burst pacer)
//!        │                    ▼
//!        │            sender thread ◀── FrameSender ◀── Sender::submit (producer)
//!        │                 │
//!        │                 ├ free-running media clock  (RTP timestamps, exact rational)
//!        │                 ├ Packetizer                (st2110-core: 2110-20 payloads)
//!        │                 ├ rtp::build_into           (headers, marker, ext-seq)
//!        │                 ├ crate::rtcp               (Sender Reports on port+1)
//!        │                 └ SenderStats               (counters, no silent drops)
//!        ▼
//!   Sender::sdp()  — what we are, declared: ts-refclk, TP=2110TPW, exact geometry
//! ```
//!
//! ```no_run
//! use std::net::{Ipv4Addr, SocketAddrV4};
//! use std::sync::Arc;
//! use lunalux_sdp::model::Rational;
//! use lunalux_stream::{Engine, SenderConfig};
//! use lunalux_timebase::{SystemTimeBase, TimeBase};
//! use st2110_core::format::{Colorimetry, VideoFormat};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = SenderConfig::new(
//!     SocketAddrV4::new(Ipv4Addr::new(239, 100, 0, 1), 5004),
//!     VideoFormat::ycbcr422_10(Colorimetry::Bt709),
//!     1920,
//!     1080,
//!     Rational::new(60, 1),
//! )?;
//!
//! let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
//! let mut engine = Engine::new(timebase);
//! let sender = engine.add_sender(config)?;
//! println!("{}", sender.sdp());          // hand this to a receiver
//!
//! while let Some(mut frame) = sender.acquire() {
//!     frame.fill_mut().fill(0x80);       // wire-native pgroups go here
//!     sender.submit(frame);              // never blocks; newest wins
//! }
//! eprintln!("{:#?}", sender.stats());
//! engine.shutdown();
//! # Ok(())
//! # }
//! ```
//!
//! # The three rules this crate is built around
//!
//! 1. **A slow consumer never stalls RX.** The delivery queue is bounded and
//!    newest-wins; a frame that cannot be delivered is counted
//!    (`frames_dropped_consumer`) and dropped. Same for a frame that cannot
//!    be *started* because the pool is empty (`frames_dropped_no_buffer`).
//! 2. **Nothing is discarded silently.** Every reason a packet or frame does
//!    not make it has a named counter ([`SessionStatsSnapshot`]), and damaged
//!    frames are delivered flagged rather than quietly dropped or quietly
//!    passed off as whole.
//! 3. **Sessions are independent.** Each owns its thread, its pools and its
//!    queues; there is no shared mutable state between two sessions, so one
//!    failing or lagging cannot affect another.
//!
//! All three hold in both directions. A sender's producer that outruns the
//! media clock loses the *oldest* queued frame, counted
//! ([`SenderStatsSnapshot::frames_dropped_queue_full`]); a producer that
//! falls behind loses a slot on the grid, counted
//! ([`SenderStatsSnapshot::slots_skipped`]) — and never the media clock's
//! accuracy, which is what keeps a receiver's rate estimator locked.
//!
//! # Clocks: nothing is assumed, everything is measured
//!
//! ADR 0010 decision 1: a receiver must never assume its clock runs at the
//! sender's rate. A free-running sender ±50 ppm away gains or loses a frame
//! every five or six minutes, which is slow enough to look like a mystery
//! and fast enough to ruin a show. So every session measures the
//! relationship instead — [`RateEstimator`] turns the two timelines a frame
//! already carries (the sender's RTP timestamp and our kernel arrival stamp)
//! into a sender rate, a clock-drift figure in ppm, and a
//! [`RateState`] saying how much measurement is behind them, all published
//! in [`SessionStatsSnapshot::rate`]. [`DisplayPacer`] is what a display
//! does about it: drop and repeat on a schedule derived from that estimate,
//! with both counted ([`PacingStats`]).
//!
//! # Testing it without hardware
//!
//! A session reads a [`PacketSource`] — the handoff surface
//! `lunalux_net::RxReceiver` already has. Anything with that shape can drive
//! the real session code, which is how the oracle pcap fixtures are replayed
//! against a [`MockTimeBase`](lunalux_timebase::MockTimeBase) to assert exact
//! frame counts, integrity and counters, with no network and no real time
//! involved (`tests/oracle_replay.rs`).

mod audio_config;
mod audio_frame;
mod audio_session;
mod audio_source;
mod audio_stats;
mod avsync;
mod coded_config;
mod coded_decode;
mod coded_sender;
mod coded_session;
mod coded_stats;
mod config;
mod drain;
mod engine;
mod error;
mod frame;
mod gpu_frame;
mod handover;
mod latency;
mod pacing;
mod planar_frame;
mod planar_stage;
mod queue;
mod rate;
mod rtcp_session;
mod sender;
mod sender_config;
mod sender_stats;
mod session;
mod source;
mod stats;
mod steady_clock;
mod take;
pub use take::LIVE_ROOM_ENV;

pub mod rtcp;

pub use audio_config::{
    audio_format_from_fmtp, AudioReceiverConfig, DEFAULT_AUDIO_PACKET_POOL_BUFFERS,
    DEFAULT_AUDIO_PACKET_QUEUE_CAPACITY, DEFAULT_AUDIO_POOL_PACKETS, DEFAULT_AUDIO_QUEUE_CAPACITY,
};
pub use audio_frame::AudioFrame;
pub use audio_session::{AudioReceiverSession, MAX_JOINING_PACKETS};
pub use audio_source::{AudioSource, Silence};
pub use audio_stats::{AudioSessionStats, AudioSessionStatsSnapshot};
pub use avsync::{
    AvSync, AvSyncConfig, AvSyncSnapshot, Essence, MediaClkPair, PairingBasis, PairingRefusal,
    DEFAULT_TOLERANCE_NS, MAX_PLAUSIBLE_MEDIACLK_SKEW_NS,
};
pub use coded_config::{
    frame_chroma, frame_depth, planar_chroma, CodedReceiverConfig, CodedSenderConfig,
    ConsumerFrames, ProducerFrames, CODED_SMPTE_STANDARD_NUMBER, DEFAULT_MAX_CODED_UNIT_BYTES,
};
pub use coded_sender::CodedSenderSession;
pub use coded_session::CodedReceiverSession;
pub use coded_stats::{
    CodedSenderInterval, CodedSenderStats, CodedSenderStatsSnapshot, CodedSessionStats,
    CodedSessionStatsSnapshot, DurationSnapshot,
};
pub use config::{
    video_format_from_fmtp, ReceiverConfig, DEFAULT_FRAME_POOL_FRAMES,
    DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS,
    DEFAULT_PACKET_QUEUE_CAPACITY, MAX_DECLARED_PACKET_BUFFER_BYTES,
};
pub use drain::{DrainSnapshot, STALL_THRESHOLD};
pub use engine::{
    host_clock_identity, AudioReceiver, CodedReceiver, CodedSender, Engine, Receiver, RxGroup,
    Sender,
};
pub use error::{ConfigError, StreamError};
pub use frame::{FrameBuf, FrameIntegrity, FramePool, FrameStorageKind, VideoFrame};
pub use gpu_frame::{DeliveredFrame, GpuVideoFrame};
pub use handover::HandOverSnapshot;
pub use latency::LatencySnapshot;
pub use lunalux_net::{RxLoopSnapshot, ThreadReservation, TxPacerSnapshot};
pub use pacing::{DisplayPacer, PacingStats, Tick};
pub use planar_frame::{PlanarFrame, PlanarFramePool, DEFAULT_PLANAR_POOL_FRAMES};
pub use queue::{channel, Delivery, FrameReceiver, FrameSender, Taken};
pub use rate::{RateEstimate, RateEstimator, RateState};
pub use rtcp_session::{
    RtcpReceiver, RtcpReceiverConfig, RtcpReceiverSession, RtcpStats, RtcpStatsSnapshot,
    RtcpStreamConfig, DEFAULT_RTCP_PACKET_BYTES, DEFAULT_RTCP_PACKET_POOL_BUFFERS,
    DEFAULT_RTCP_PACKET_QUEUE_CAPACITY,
};
pub use sender::SenderSession;
pub use sender_config::{
    total_lines_for_height, AudioConfig, Continuity, SenderConfig, TakeMode,
    DEFAULT_AUDIO_PAYLOAD_TYPE, DEFAULT_AUDIO_PORT_OFFSET, DEFAULT_PAYLOAD_BUDGET,
    DEFAULT_RTCP_INTERVAL_NS, DEFAULT_SEND_POOL_FRAMES, DEFAULT_SEND_QUEUE_CAPACITY,
    DEFAULT_TX_BUFFER_BYTES, DEFAULT_TX_POOL_BUFFERS, DEFAULT_TX_QUEUE_CAPACITY,
    LARGE_PACKET_PAYLOAD_BUDGET, SMPTE_STANDARD_NUMBER, TP_MODE,
};
pub use sender_stats::{SenderStats, SenderStatsSnapshot};
pub use session::{ReceiverSession, SessionId, RASTER_MISMATCH_AFTER};
pub use source::PacketSource;
pub use stats::{SessionStats, SessionStatsSnapshot};
