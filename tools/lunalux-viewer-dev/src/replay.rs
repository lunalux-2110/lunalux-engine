//! Replaying a pcap fixture into a real receiver session, at the cadence
//! the capture was taken at.
//!
//! This is the `PacketSource` seam `lunalux-stream` opened for exactly this
//! (frame-model.md: "a test replays a pcap... it exists so the
//! deterministic replay tests drive the real session code rather than a
//! copy of it"). Nothing below `Engine::add_receiver_with_source` knows the
//! packets came from a file: the same RTP parsing, the same reassembly, the
//! same delivery queue, the same counters.
//!
//! Two things this adds over the test replay sources:
//!
//! - **Pacing from the capture's own timestamps.** A 1080p60 capture
//!   replays at 60 fps because that is what its record timestamps say, not
//!   because anything here was told the frame rate. A viewer showing a
//!   fixture should look like the stream looked.
//! - **Looping.** A five-frame fixture is a one-twelfth-of-a-second video;
//!   for looking at a picture in a window it has to repeat, with the loop
//!   seam handled honestly (see [`PcapReplaySource::next_packet`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_stream::PacketSource;
use lunalux_timebase::TimeBase;

use crate::pcap::CapturedPacket;

/// How fast to hand packets to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// Follow the capture's record timestamps in real time — what the
    /// viewer wants, so a 60 fps capture looks like 60 fps.
    Captured,
    /// Hand over packets as fast as the session will take them — what a
    /// test wants, so a parity check is not a wall-clock wait.
    AsFastAsPossible,
}

/// A pcap fixture as a session packet source.
pub struct PcapReplaySource {
    packets: Arc<Vec<CapturedPacket>>,
    pool: BufferPool,
    clock: Arc<dyn TimeBase>,
    pacing: Pacing,
    looping: bool,
    flow: FlowId,
    /// Index of the next packet to hand over.
    next: usize,
    /// Wall-clock instant that the current pass's first packet was released
    /// at, and the capture timestamp it corresponds to. Reset each loop so
    /// drift cannot accumulate across passes.
    epoch: Option<(Instant, u64)>,
    finished: bool,
    packets_sent: u64,
    bytes_sent: u64,
    loops: u64,
}

impl PcapReplaySource {
    /// A source that replays `packets` (in capture order), stamping each
    /// with `clock`.
    ///
    /// Panics if `packets` is empty — an empty replay is a caller mistake
    /// the CLI catches with a message naming the capture, and there is no
    /// sensible session to start on no packets.
    pub fn new(
        packets: Arc<Vec<CapturedPacket>>,
        clock: Arc<dyn TimeBase>,
        pacing: Pacing,
        looping: bool,
        flow: FlowId,
    ) -> Self {
        assert!(!packets.is_empty(), "a replay needs at least one packet");
        let buffer_bytes = packets
            .iter()
            .map(|p| p.payload.len())
            .max()
            .unwrap_or(1500)
            .max(1);
        Self {
            packets,
            // Deliberately modest: a source that can only hand out packets
            // as fast as buffers come back is how the real RX path behaves
            // under load, and a replay should not be gentler than reality.
            pool: BufferPool::new(256, buffer_bytes).expect("a valid packet pool"),
            clock,
            pacing,
            looping,
            flow,
            next: 0,
            epoch: None,
            finished: false,
            packets_sent: 0,
            bytes_sent: 0,
            loops: 0,
        }
    }

    /// How many times the capture has played through.
    pub fn loops(&self) -> u64 {
        self.loops
    }

    /// Whether the next packet is due yet, and which one it is.
    ///
    /// The loop seam is where this earns its keep. A capture's last
    /// timestamp to its first is not a frame period — it is wherever the
    /// capture happened to be cut — so carrying that gap across the seam
    /// would stall the picture for an arbitrary time. Instead each pass
    /// starts its own epoch at the moment the previous pass ran out, which
    /// makes the seam a single frame-boundary hiccup rather than a
    /// variable-length freeze. (The session sees the wrapped RTP timestamps
    /// as a wild jump and resyncs — a counted, honest event, not a hidden
    /// one; `sequence_resyncs` ticks once per loop.)
    fn due(&mut self) -> Option<usize> {
        if self.next >= self.packets.len() {
            return None;
        }
        if self.pacing == Pacing::AsFastAsPossible {
            return Some(self.next);
        }
        let (started_at, first_ts) = *self.epoch.get_or_insert_with(|| {
            (
                Instant::now(),
                self.packets[self.next.min(self.packets.len() - 1)].timestamp_ns,
            )
        });
        // Captures can carry a non-monotonic timestamp; treat a backwards
        // step as "due now" rather than as a huge delay.
        let offset_ns = self.packets[self.next]
            .timestamp_ns
            .saturating_sub(first_ts);
        if started_at.elapsed() >= Duration::from_nanos(offset_ns) {
            Some(self.next)
        } else {
            None
        }
    }

    /// Advance past the packet just handed out, wrapping if looping.
    fn advance(&mut self) {
        self.next += 1;
        if self.next < self.packets.len() {
            return;
        }
        if self.looping {
            self.next = 0;
            self.epoch = None;
            self.loops += 1;
        } else {
            self.finished = true;
        }
    }

    /// The next packet, if one is due and a buffer is free.
    fn next_packet(&mut self) -> Option<RxPacket> {
        let index = self.due()?;
        // No free buffer: the session still holds them all. Same answer the
        // real receiver gives — nothing right now — and no allocation.
        let mut buf = self.pool.acquire()?;
        let payload = &self.packets[index].payload;
        buf.fill_mut()[..payload.len()].copy_from_slice(payload);
        buf.set_len(payload.len());
        self.packets_sent += 1;
        self.bytes_sent += payload.len() as u64;
        self.advance();
        Some(RxPacket {
            data: buf,
            rx_time: self.clock.now(),
            flow: self.flow,
        })
    }
}

impl PacketSource for PcapReplaySource {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if self.finished {
            return None;
        }
        self.next_packet()
    }

    fn is_running(&self) -> bool {
        !self.finished
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        // A file has no sockets, so every other RX counter is honestly
        // zero: nothing here can drop, truncate or fail to stamp a packet.
        RxStatsSnapshot {
            packets: self.packets_sent,
            bytes: self.bytes_sent,
            ..RxStatsSnapshot::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::SystemTimeBase;

    fn packets(count: usize, step_ns: u64) -> Arc<Vec<CapturedPacket>> {
        Arc::new(
            (0..count)
                .map(|i| CapturedPacket {
                    timestamp_ns: 1_000_000_000 + i as u64 * step_ns,
                    payload: vec![i as u8; 16],
                })
                .collect(),
        )
    }

    fn clock() -> Arc<dyn TimeBase> {
        Arc::new(SystemTimeBase::new())
    }

    #[test]
    fn an_unpaced_replay_hands_over_every_packet_once_and_then_stops() {
        let mut source = PcapReplaySource::new(
            packets(5, 1_000_000),
            clock(),
            Pacing::AsFastAsPossible,
            false,
            FlowId(0),
        );
        let mut seen = Vec::new();
        while let Some(packet) = source.try_recv() {
            seen.push(packet.data[0]);
        }
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
        assert!(!source.is_running(), "a non-looping replay ends");
        assert_eq!(source.stats_snapshot().packets, 5);
    }

    #[test]
    fn a_looping_replay_never_ends_and_counts_its_passes() {
        let mut source = PcapReplaySource::new(
            packets(3, 1_000_000),
            clock(),
            Pacing::AsFastAsPossible,
            true,
            FlowId(0),
        );
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(
                source
                    .try_recv()
                    .expect("a looping replay always has more")
                    .data[0],
            );
        }
        assert_eq!(seen, vec![0, 1, 2, 0, 1, 2, 0]);
        assert!(source.is_running());
        assert_eq!(source.loops(), 2);
    }

    #[test]
    fn captured_pacing_releases_the_first_packet_at_once_and_holds_the_next() {
        // 100 ms apart: far longer than this test takes to run, so the
        // second packet is provably not due yet.
        let mut source = PcapReplaySource::new(
            packets(2, 100_000_000),
            clock(),
            Pacing::Captured,
            false,
            FlowId(0),
        );
        assert!(source.try_recv().is_some(), "the first packet is due now");
        assert!(
            source.try_recv().is_none(),
            "the second is 100 ms into the capture and must wait"
        );
        assert!(source.is_running(), "waiting is not finishing");
    }

    #[test]
    fn a_capture_whose_timestamps_go_backwards_does_not_stall() {
        let backwards = vec![
            CapturedPacket {
                timestamp_ns: 5_000_000_000,
                payload: vec![0; 16],
            },
            CapturedPacket {
                timestamp_ns: 1_000_000_000,
                payload: vec![1; 16],
            },
        ];
        let mut source = PcapReplaySource::new(
            Arc::new(backwards),
            clock(),
            Pacing::Captured,
            false,
            FlowId(0),
        );
        assert!(source.try_recv().is_some());
        assert!(
            source.try_recv().is_some(),
            "a backwards timestamp is due immediately, not in the far future"
        );
    }
}
