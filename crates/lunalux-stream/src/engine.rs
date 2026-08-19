//! The engine container: N sessions, one clock, clean startup and teardown.
//!
//! An [`Engine`] owns sessions and hands out [`Receiver`] handles. It is
//! deliberately thin — a session needs nothing from its engine once it is
//! running, which is exactly why sessions are isolated from each other. What
//! the engine adds is the shared timebase, identity, and a teardown that
//! actually joins threads instead of hoping.

use std::fmt;
use std::sync::Arc;

use lunalux_net::{
    spawn_rx, BufferPool, FlowId, ReceivePath, RxSocket, RxSocketConfig, ThreadReservation,
};
use lunalux_timebase::TimeBase;

use crate::config::ReceiverConfig;
use crate::drain::DrainSnapshot;
use crate::error::StreamError;
use crate::queue::FrameReceiver;
use crate::session::{ReceiverSession, SessionId};
use crate::source::PacketSource;
use crate::stats::{SessionStats, SessionStatsSnapshot};

/// A consumer's handle on one receiver session: where its frames come out,
/// and what its counters say.
///
/// Dropping it does *not* stop the session (that is the engine's job); it
/// only tells the session nobody is listening, which the session records as
/// `frames_dropped_consumer` and otherwise survives.
#[derive(Debug)]
pub struct Receiver {
    id: SessionId,
    name: String,
    frames: FrameReceiver,
    stats: Arc<SessionStats>,
    receive_path: Option<ReceivePath>,
    receive_path_note: Option<String>,
    thread_policy: Option<ThreadReservation>,
}

impl Receiver {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The frame queue: `try_recv`, `recv`, `recv_timeout`, `try_recv_latest`.
    pub fn frames(&self) -> &FrameReceiver {
        &self.frames
    }

    /// Counters as of now. Keeps working after the session is torn down.
    pub fn stats(&self) -> SessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// What this session's thread has been doing between packets, per
    /// [`SessionStats::drain`]. Also keeps working after teardown.
    pub fn drain(&self) -> DrainSnapshot {
        self.stats.drain()
    }

    /// Which receive backend this session's packets are arriving over, or
    /// `None` for a session fed by something other than the network (a
    /// replayed capture, a test harness).
    ///
    /// Worth surfacing this far up because it is not a detail: on Darwin
    /// the difference between the BPF path and the socket path is the
    /// difference between a clean 1080p60 and half of it (ADR 0012), so
    /// any measurement that did not record which one it used cannot be
    /// interpreted. `probe live` prints it at session start.
    ///
    /// It is also the resolution of every `rx_time` this session's packets
    /// carry, and therefore of `stats().latency`'s arrival side (M3-04):
    /// [`ReceivePath::Bpf`] means `rx_time` is anchored once per receive
    /// batch, not stamped per packet by the kernel — see `crate::latency`'s
    /// module docs.
    pub fn receive_path(&self) -> Option<ReceivePath> {
        self.receive_path
    }

    /// Why the preferred receive backend is not the one in use, if it is
    /// not — usually a host that has not been granted packet capture.
    pub fn receive_path_note(&self) -> Option<&str> {
        self.receive_path_note.as_deref()
    }

    /// The real-time reservation in force on this session's thread, or
    /// `None` at ordinary priority.
    ///
    /// Surfaced here for the same reason as `receive_path`: it is the
    /// difference between a session that keeps draining its queue on a busy
    /// machine and one that does not (M2-10), so a measurement that did not
    /// record it cannot be interpreted.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// Drop the handle but keep the frame queue.
    pub fn into_frames(self) -> FrameReceiver {
        self.frames
    }
}

/// Owns the running sessions and the clock they share.
///
/// ```no_run
/// use std::sync::Arc;
/// use lunalux_stream::{Engine, ReceiverConfig};
/// use lunalux_timebase::{SystemTimeBase, TimeBase};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let sdp = lunalux_sdp::parse(&std::fs::read_to_string("stream.sdp")?)?;
/// let config = ReceiverConfig::from_stream_description(&sdp.description)?;
///
/// let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
/// let mut engine = Engine::new(timebase);
/// let receiver = engine.add_receiver(config)?;
///
/// while let Some(frame) = receiver.frames().recv() {
///     println!("frame {} {} {}", frame.index, frame.rtp_time, frame.integrity);
/// }                                  // frame dropped -> buffer recycled
/// eprintln!("{:?}", receiver.stats());
/// # Ok(())
/// # }
/// ```
pub struct Engine {
    timebase: Arc<dyn TimeBase>,
    sessions: Vec<ReceiverSession>,
    next_id: u64,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `dyn TimeBase` is not Debug (a clock is not data); report what it
        // says about itself instead.
        f.debug_struct("Engine")
            .field("clock", &self.timebase.quality().source)
            .field("sessions", &self.sessions.len())
            .finish()
    }
}

impl Engine {
    /// A new, empty engine on `timebase`.
    ///
    /// Every session it starts stamps its packets from this clock, so frames
    /// from different sessions are directly comparable — which is what A/V
    /// sync (M5) will need.
    pub fn new(timebase: Arc<dyn TimeBase>) -> Self {
        Self {
            timebase,
            sessions: Vec::new(),
            next_id: 0,
        }
    }

    /// The clock every session in this engine shares.
    pub fn timebase(&self) -> &Arc<dyn TimeBase> {
        &self.timebase
    }

    /// Open the sockets `config` describes and start a receiver session on
    /// them.
    ///
    /// The session gets its own RX thread, packet pool and frame pool, which
    /// is what makes it independent of every other session. Failures a human
    /// can fix (no such interface, group refused, permission denied) come back
    /// here, synchronously, before any thread is spawned.
    pub fn add_receiver(&mut self, config: ReceiverConfig) -> Result<Receiver, StreamError> {
        let group = *config.bind.ip();
        let mut socket_config = if group.is_multicast() {
            RxSocketConfig::multicast(group, config.bind.port())
        } else {
            RxSocketConfig::unicast(config.bind)
        };
        socket_config.interface = config.interface.clone();
        socket_config.sources = config.sources.clone();
        let socket = RxSocket::bind(&socket_config)?;

        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let source = spawn_rx(
            vec![socket],
            pool,
            Arc::clone(&self.timebase),
            config.packet_queue_capacity,
        )?;

        // Captured before the source is moved into the session: this is
        // the only moment the engine can see which backend was selected.
        let receive_path = Some(source.receive_path());
        let receive_path_note = source.receive_path_note().map(str::to_string);

        // One socket in the set, so this session's packets are flow 0.
        let mut receiver = self.add_receiver_with_source(config, source, FlowId(0))?;
        receiver.receive_path = receive_path;
        receiver.receive_path_note = receive_path_note;
        Ok(receiver)
    }

    /// Start a receiver session fed by a packet source you already have — a
    /// shared RX thread, a replayed capture, a test harness.
    ///
    /// `flow` says which of that source's flows is this session's
    /// ([`FlowId`] is the index of the socket in the set given to `spawn_rx`);
    /// packets from other flows are counted as `packets_ignored_flow` and
    /// ignored.
    pub fn add_receiver_with_source<S: PacketSource + 'static>(
        &mut self,
        config: ReceiverConfig,
        source: S,
        flow: FlowId,
    ) -> Result<Receiver, StreamError> {
        let id = SessionId(self.next_id);
        let name = config.name.clone();
        let (session, frames) =
            ReceiverSession::spawn(id, config, source, flow, Arc::clone(&self.timebase))?;
        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        self.next_id += 1;
        self.sessions.push(session);
        Ok(Receiver {
            id,
            name,
            frames,
            stats,
            receive_path: None,
            receive_path_note: None,
            thread_policy,
        })
    }

    /// Sessions currently running (or finished but not yet removed).
    pub fn sessions(&self) -> &[ReceiverSession] {
        &self.sessions
    }

    /// How many sessions this engine holds.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// One session by id.
    pub fn session(&self, id: SessionId) -> Option<&ReceiverSession> {
        self.sessions.iter().find(|s| s.id() == id)
    }

    /// Stop one session and wait for its thread, returning its final
    /// counters.
    pub fn stop_session(&mut self, id: SessionId) -> Option<SessionStatsSnapshot> {
        let index = self.sessions.iter().position(|s| s.id() == id)?;
        Some(self.sessions.remove(index).stop())
    }

    /// Stop every session and wait for their threads. Returns each session's
    /// final counters, in the order they were added.
    pub fn shutdown(&mut self) -> Vec<(SessionId, SessionStatsSnapshot)> {
        self.sessions
            .drain(..)
            .map(|session| (session.id(), session.stop()))
            .collect()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Sessions stop themselves on drop; being explicit keeps teardown
        // order obvious to a reader.
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::MockTimeBase;

    #[test]
    fn a_new_engine_holds_no_sessions_and_reports_its_clock() {
        let engine = Engine::new(Arc::new(MockTimeBase::new()));
        assert_eq!(engine.session_count(), 0);
        assert!(engine.sessions().is_empty());
        assert_eq!(engine.timebase().quality().source, "mock");
        assert!(engine.session(SessionId(0)).is_none());
    }
}
