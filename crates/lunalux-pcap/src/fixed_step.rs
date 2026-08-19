//! A minimal replay source for tests that want a deterministic clock rather
//! than [`crate::replay::PcapReplaySource`]'s wall-clock/capture-timestamp
//! pacing.
//!
//! `timebase-trait.md` rule 4: "any engine logic that can't run against the
//! mock is wrongly coupled to real time." A session-throughput or
//! oracle-replay test wants every `rx_time` (and therefore every frame's
//! `arrival`) to be a deterministic function of the capture, not of how
//! fast the test machine happens to run — so this source takes pre-read
//! payloads and a [`MockTimeBase`] it advances by a fixed step per packet,
//! rather than pacing off capture timestamps against real time.
//!
//! Compiled only with the `mock` feature, mirroring `lunalux-timebase`'s own
//! gating: production tools (`lunalux-probe`, `lunalux-viewer-dev`) have no
//! use for a clock only a test can drive.

use std::sync::Arc;
use std::time::Duration;

use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_stream::PacketSource;
use lunalux_timebase::{MockTimeBase, TimeBase};

/// Replays pre-read UDP payloads into a session.
///
/// Implements [`PacketSource`], so the session under test is the real
/// session: same thread, same parsing, same reassembly, same delivery. What
/// changes is only where the bytes and the timestamps come from — a
/// [`MockTimeBase`] the source advances by a fixed step per packet, so every
/// `rx_time`, and therefore every frame's `arrival`, is a deterministic
/// function of the capture rather than of how fast this machine runs.
pub struct ReplaySource {
    payloads: Arc<Vec<Vec<u8>>>,
    pool: BufferPool,
    clock: Arc<MockTimeBase>,
    step: Duration,
    next: usize,
    flow: FlowId,
    packets: u64,
    bytes: u64,
}

impl ReplaySource {
    /// A source that hands out `payloads` one at a time, advancing `clock` by
    /// `step` per packet.
    pub fn new(
        payloads: Arc<Vec<Vec<u8>>>,
        clock: Arc<MockTimeBase>,
        step: Duration,
        flow: FlowId,
    ) -> Self {
        let buffer_bytes = payloads.iter().map(Vec::len).max().unwrap_or(1500).max(1);
        Self {
            payloads,
            // Small on purpose: a session must survive a source that can only
            // hand out packets as fast as buffers come back, which is exactly
            // how the real RX path behaves under load.
            pool: BufferPool::new(64, buffer_bytes).expect("valid pool"),
            clock,
            step,
            next: 0,
            flow,
            packets: 0,
            bytes: 0,
        }
    }
}

impl PacketSource for ReplaySource {
    fn try_recv(&mut self) -> Option<RxPacket> {
        let payload = self.payloads.get(self.next)?;
        // No buffer free: the session is still holding one. Same answer the
        // real receiver gives — nothing right now — and no allocation.
        let mut buf = self.pool.acquire()?;
        buf.fill_mut()[..payload.len()].copy_from_slice(payload);
        buf.set_len(payload.len());
        self.clock.advance(self.step);
        self.next += 1;
        self.packets += 1;
        self.bytes += payload.len() as u64;
        Some(RxPacket {
            data: buf,
            rx_time: self.clock.now(),
            flow: self.flow,
        })
    }

    fn is_running(&self) -> bool {
        self.next < self.payloads.len()
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot {
            packets: self.packets,
            bytes: self.bytes,
            ..RxStatsSnapshot::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_the_mock_clock_by_one_step_per_packet_and_then_stops() {
        let payloads = Arc::new(vec![vec![1u8, 2], vec![3u8, 4, 5]]);
        let clock = Arc::new(MockTimeBase::new());
        let mut source = ReplaySource::new(
            Arc::clone(&payloads),
            Arc::clone(&clock),
            Duration::from_millis(10),
            FlowId(0),
        );

        assert!(source.is_running());
        let first = source.try_recv().expect("first payload");
        assert_eq!(&first.data[..], &[1, 2]);
        assert_eq!(clock.now().0, 10_000_000);

        let second = source.try_recv().expect("second payload");
        assert_eq!(&second.data[..], &[3, 4, 5]);
        assert_eq!(clock.now().0, 20_000_000);

        assert!(source.try_recv().is_none());
        assert!(!source.is_running());
        assert_eq!(source.stats_snapshot().packets, 2);
        assert_eq!(source.stats_snapshot().bytes, 5);
    }
}
