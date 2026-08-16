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
    /// Receive time, read from the injected timebase immediately after the
    /// `recv` that produced this packet returned. Software stamp: it
    /// includes kernel queueing and our own scheduling delay.
    pub rx_time: MediaTime,
    /// Which socket it arrived on.
    pub flow: FlowId,
}
