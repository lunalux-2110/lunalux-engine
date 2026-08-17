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
//! # Testing it without hardware
//!
//! A session reads a [`PacketSource`] — the handoff surface
//! `lunalux_net::RxReceiver` already has. Anything with that shape can drive
//! the real session code, which is how the oracle pcap fixtures are replayed
//! against a [`MockTimeBase`](lunalux_timebase::MockTimeBase) to assert exact
//! frame counts, integrity and counters, with no network and no real time
//! involved (`tests/oracle_replay.rs`).

mod config;
mod engine;
mod error;
mod frame;
mod queue;
mod session;
mod source;
mod stats;

pub use config::{
    video_format_from_fmtp, ReceiverConfig, DEFAULT_FRAME_POOL_FRAMES,
    DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS,
    DEFAULT_PACKET_QUEUE_CAPACITY,
};
pub use engine::{Engine, Receiver};
pub use error::{ConfigError, StreamError};
pub use frame::{FrameBuf, FrameIntegrity, FramePool, VideoFrame};
pub use queue::{channel, Delivery, FrameReceiver, FrameSender};
pub use session::{ReceiverSession, SessionId};
pub use source::PacketSource;
pub use stats::{SessionStats, SessionStatsSnapshot};
