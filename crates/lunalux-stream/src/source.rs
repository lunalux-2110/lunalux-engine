//! Where a session's packets come from.
//!
//! A live session reads `lunalux_net::RxReceiver`. A test replays a pcap. A
//! future probe mode might tee packets from somewhere else entirely. All any
//! of them has to be is *the handoff surface `RxReceiver` already has*: take
//! a packet if one is ready, never block, and report your counters. That is
//! this trait, and it exists so the deterministic replay tests drive the real
//! session code rather than a copy of it.

use lunalux_net::{RxFlow, RxPacket, RxReceiver, RxStatsSnapshot};

/// A source of received packets for one session thread.
///
/// `&mut self`: a session owns its source exclusively, which lets a source
/// keep whatever cursor it needs (a replay position, a batch buffer) without
/// interior mutability.
pub trait PacketSource: Send {
    /// Take the next packet, or `None` if none is ready. Must never block —
    /// the session thread has counters to publish and a shutdown flag to
    /// check.
    fn try_recv(&mut self) -> Option<RxPacket>;

    /// Whether the source can still produce packets. `false` tells the
    /// session its stream has ended: it flushes the frame in flight and
    /// stops.
    fn is_running(&self) -> bool;

    /// The source's counters, mirrored into session stats so one snapshot
    /// explains the whole path. A source with no network counters of its own
    /// returns `RxStatsSnapshot::default()`.
    fn stats_snapshot(&self) -> RxStatsSnapshot;

    /// Packets waiting to be taken, if this source queues them. The session
    /// thread samples it to publish a high-water mark, because the depth
    /// this reaches is the margin left before `drops_queue_full` starts
    /// counting.
    ///
    /// Defaults to 0: a source that hands packets over one at a time from
    /// somewhere that cannot overflow (a replayed capture) has no depth to
    /// report, and reporting a fictional one would put a number in
    /// `DrainSnapshot::queue_depth_max` that means nothing.
    fn queued(&self) -> usize {
        0
    }
}

impl PacketSource for RxReceiver {
    fn try_recv(&mut self) -> Option<RxPacket> {
        RxReceiver::try_recv(self)
    }

    fn is_running(&self) -> bool {
        RxReceiver::is_running(self)
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxReceiver::stats_snapshot(self)
    }

    fn queued(&self) -> usize {
        RxReceiver::queued(self)
    }
}

/// One flow of a shared RX thread (`lunalux_net::spawn_rx_flows`), which is
/// what [`Engine::add_receivers`](crate::Engine::add_receivers) gives each
/// of its sessions.
///
/// The same handoff surface as [`RxReceiver`], one layer finer: this one
/// yields only its own flow's packets and reports only its own flow's
/// counters, so N sessions can share one BPF tap without reading each
/// other's numbers.
impl PacketSource for RxFlow {
    fn try_recv(&mut self) -> Option<RxPacket> {
        RxFlow::try_recv(self)
    }

    fn is_running(&self) -> bool {
        RxFlow::is_running(self)
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxFlow::stats_snapshot(self)
    }

    fn queued(&self) -> usize {
        RxFlow::queued(self)
    }
}
