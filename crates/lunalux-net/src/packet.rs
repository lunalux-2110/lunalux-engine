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
