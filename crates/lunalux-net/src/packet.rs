//! What comes out of the RX path: `../lunalux-meta/interfaces/packet-model.md`.

use lunalux_timebase::MediaTime;

use crate::pool::PoolBuf;

/// Which configured flow a packet arrived on.
///
/// One RX thread can serve several sockets (several 2110 essences, or the
/// two legs of a 2022-7 pair); the `FlowId` is the index of the
/// [`RxSocket`](crate::RxSocket) in the set handed to
/// [`spawn_rx`](crate::spawn_rx), so consumers can demultiplex without
/// re-inspecting addresses on the hot path.
///
/// packet-model.md names `FlowId` but does not define its shape; `u16` is
/// this crate's proposal (flagged in the M2-01 SESSION-NOTES) — small
/// enough to keep `RxPacket` compact, far more flows than one RX thread
/// can ever carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FlowId(pub u16);

/// One received UDP datagram plus its receive metadata.
///
/// The buffer is owned and comes from a [`BufferPool`](crate::BufferPool);
/// dropping the packet returns it to the pool. Hold packets no longer than
/// you must — a held packet is a buffer the RX thread cannot reuse, and
/// pool exhaustion is a counted drop.
#[derive(Debug)]
pub struct RxPacket {
    /// The full UDP payload (RTP header included — this crate does not
    /// parse RTP), exactly as many bytes as were received.
    pub data: PoolBuf,
    /// Receive time, best available for whichever backend delivered this
    /// packet ([`crate::ReceivePath`], readable from the receiver that
    /// produced it):
    ///
    /// - **Socket path**: the kernel's own receive timestamp when the
    ///   platform and this datagram delivered one (packet-model.md's
    ///   ratified `rx_time` source — `SCM_TIMESTAMP_MONOTONIC` on Darwin,
    ///   mapped into the injected timebase), otherwise the injected
    ///   timebase read immediately after `recv` returned for this
    ///   datagram alone. Per-packet resolution either way.
    /// - **BPF path** (M3-04): Darwin's BPF has no monotonic-domain
    ///   timestamp to offer, so every packet takes the injected timebase
    ///   read once per `read()` batch, backdated within the batch by the
    ///   kernel's own (wall-clock) `bh_tstamp` delta — honest about
    ///   relative spacing, but never a per-packet kernel stamp.
    ///
    /// The two are not distinguishable from this field alone;
    /// [`crate::RxStatsSnapshot::rx_time_fallbacks`] counts how often the
    /// fallback was taken (always, on the BPF path — see its own doc).
    pub rx_time: MediaTime,
    /// Which socket it arrived on.
    pub flow: FlowId,
}

/// One UDP datagram to transmit, plus when it should leave.
///
/// The mirror image of [`RxPacket`], and packet-model.md rule 4's "the same
/// pool/queue discipline applies in reverse": the buffer comes from a
/// [`BufferPool`](crate::BufferPool), dropping the packet returns it, and
/// the TX thread holds it only until the datagram is on its way.
///
/// # The departure-time contract (M4-01, proposed)
///
/// `depart` is a *target*, in the same [`MediaTime`] domain as the
/// [`TimeBase`](lunalux_timebase::TimeBase) handed to
/// [`spawn_tx`](crate::spawn_tx) — not a promise. ADR 0008 paces per burst,
/// never per packet: the TX thread wakes on burst boundaries and emits
/// everything due before the *next* one, so a packet leaves at the boundary
/// at or before its target and is up to one burst period early. Ordering
/// within a burst is the order it was queued in; spacing within a burst is
/// the NIC's business (ADR 0008 clause 3).
///
/// Two rules the sender relies on, both cheap for a caller to keep:
///
/// - **Queue in non-decreasing `depart` order.** The TX thread looks at one
///   packet at a time and stops at the first that is not yet due, so a
///   packet queued behind a later-departing one waits for it.
/// - **Queue ahead of time.** A packet handed over after its target has
///   passed still goes out — on the next boundary, counted by
///   [`TxStatsSnapshot::packets_late`](crate::TxStatsSnapshot::packets_late).
#[derive(Debug)]
pub struct TxPacket {
    /// The datagram to send, exactly as it should appear on the wire
    /// (this crate adds no headers and parses no RTP).
    pub data: PoolBuf,
    /// When this datagram should leave, in the sender's timebase.
    pub depart: MediaTime,
    /// Which configured socket to send it on: the index of the
    /// [`TxSocket`](crate::TxSocket) in the set handed to
    /// [`spawn_tx`](crate::spawn_tx), exactly as [`FlowId`] labels receive
    /// sockets.
    pub flow: FlowId,
}
