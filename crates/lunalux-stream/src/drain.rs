//! What the session thread was doing while the RX queue filled up.
//!
//! M2-09 left one thing lost: with BPF carrying the whole 259k pkt/s,
//! *every* remaining dropped packet was `drops_queue_full` — the bounded
//! RX → session queue overflowing 189 times in 600 s. That counter says a
//! packet died and which layer killed it, which is the counter discipline
//! working, but it cannot say **why**: the session thread was "elsewhere"
//! for ~16 ms and nothing recorded where.
//!
//! This is that recorder. Per drain-loop iteration (about 5 000 a second,
//! not 259 000) it costs two `Instant::now()` reads and a handful of
//! relaxed atomics, and it separates the three explanations that a full
//! queue is consistent with:
//!
//! | question | field |
//! |---|---|
//! | Is the thread simply short of CPU for the work? | `busy_ns` vs elapsed |
//! | Did it stop running for long enough to overflow? | `stalls`, `stall_max_ns` |
//! | Was it stuck in the frame channel's mutex? | `frame_handoff_max_ns` |
//!
//! `queue_depth_max` is the high-water mark those explanations are judged
//! against: it is how close the queue came to the overflow that
//! `drops_queue_full` counts, sampled where the backlog is largest.
//!
//! The frame pool is deliberately not timed. Acquiring a buffer is a
//! lock-free pop off `BufferPool`'s free list, so it cannot block; when it
//! fails it fails instantly and `frames_dropped_no_buffer` already counts
//! it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A drain-loop gap at least this long is recorded as a stall.
///
/// The queue this protects holds `packet_queue_capacity` packets — 4096 by
/// default, ~15.8 ms of 1080p60. 2 ms is comfortably below the depth that
/// would overflow it and comfortably above [`IDLE_SLEEP`], so a stall here
/// means "not running", never "nothing had arrived yet".
///
/// [`IDLE_SLEEP`]: crate::session
pub const STALL_THRESHOLD: Duration = Duration::from_millis(2);

/// Live drain-loop instrumentation, written by one session thread and read
/// by whoever wants a snapshot.
#[derive(Debug, Default)]
pub(crate) struct DrainStats {
    busy_ns: AtomicU64,
    iterations: AtomicU64,
    stalls: AtomicU64,
    stall_max_ns: AtomicU64,
    stall_total_ns: AtomicU64,
    queue_depth_max: AtomicU64,
    frame_handoff_max_ns: AtomicU64,
    frame_handoff_total_ns: AtomicU64,
    frame_handoffs: AtomicU64,
}

impl DrainStats {
    /// Record one pass of the drain loop: `busy` doing its own work, after
    /// a gap of `gap` in which it was not looking at the source, with
    /// `queued` packets waiting when it looked.
    pub(crate) fn record_pass(&self, gap: Duration, busy: Duration, queued: usize) {
        self.iterations.fetch_add(1, Ordering::Relaxed);
        self.busy_ns
            .fetch_add(busy.as_nanos() as u64, Ordering::Relaxed);
        self.queue_depth_max
            .fetch_max(queued as u64, Ordering::Relaxed);
        if gap >= STALL_THRESHOLD {
            let gap_ns = gap.as_nanos() as u64;
            self.stalls.fetch_add(1, Ordering::Relaxed);
            self.stall_total_ns.fetch_add(gap_ns, Ordering::Relaxed);
            self.stall_max_ns.fetch_max(gap_ns, Ordering::Relaxed);
        }
    }

    /// Record how long one frame spent being handed to the delivery queue —
    /// the frame channel's `Mutex`, which frame-model.md asks us to keep
    /// honest about.
    pub(crate) fn record_frame_handoff(&self, took: Duration) {
        let ns = took.as_nanos() as u64;
        self.frame_handoffs.fetch_add(1, Ordering::Relaxed);
        self.frame_handoff_total_ns.fetch_add(ns, Ordering::Relaxed);
        self.frame_handoff_max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> DrainSnapshot {
        let stalls = self.stalls.load(Ordering::Relaxed);
        let handoffs = self.frame_handoffs.load(Ordering::Relaxed);
        DrainSnapshot {
            iterations: self.iterations.load(Ordering::Relaxed),
            busy_ns: self.busy_ns.load(Ordering::Relaxed),
            stalls,
            stall_max_ns: self.stall_max_ns.load(Ordering::Relaxed),
            stall_total_ns: self.stall_total_ns.load(Ordering::Relaxed),
            queue_depth_max: self.queue_depth_max.load(Ordering::Relaxed) as usize,
            frame_handoffs: handoffs,
            frame_handoff_max_ns: self.frame_handoff_max_ns.load(Ordering::Relaxed),
            frame_handoff_total_ns: self.frame_handoff_total_ns.load(Ordering::Relaxed),
        }
    }
}

/// What the session thread's drain loop did, as of one moment.
///
/// Read this next to `rx.drops_queue_full`: that counter says packets were
/// lost between the RX thread and the session thread, and these fields say
/// which of the three possible reasons it was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainSnapshot {
    /// Passes of the drain loop.
    pub iterations: u64,
    /// Time the session thread spent inside the drain loop doing its own
    /// work: parsing, placing pixels, closing frames. Divide by the
    /// session's wall-clock life for the duty cycle — which is what a
    /// scheduling reservation for this thread has to be sized from.
    pub busy_ns: u64,
    /// Gaps of at least [`STALL_THRESHOLD`] between one pass of the drain
    /// loop and the next: the session thread was not looking at the queue.
    /// Non-zero here with `drops_queue_full` non-zero is the scheduling
    /// diagnosis; zero here is what clears it.
    pub stalls: u64,
    /// The longest such gap.
    pub stall_max_ns: u64,
    /// All of them added up, so the share of the session's life spent
    /// stalled is computable rather than inferred from the worst one.
    pub stall_total_ns: u64,
    /// The most packets ever waiting in the RX → session queue when the
    /// session thread came back to look. Compare with
    /// `ReceiverConfig::packet_queue_capacity`: reaching it is what
    /// `drops_queue_full` counts, and how far short of it this stops is the
    /// only measure of margin there is.
    pub queue_depth_max: usize,
    /// Frames handed to the delivery queue.
    pub frame_handoffs: u64,
    /// The longest single handoff — time spent inside `FrameSender::send`,
    /// which takes the frame channel's mutex. A figure in microseconds
    /// clears that mutex as a suspect; a figure near `stall_max_ns` would
    /// convict it.
    pub frame_handoff_max_ns: u64,
    /// All handoffs added up, for the mean.
    pub frame_handoff_total_ns: u64,
}

impl DrainSnapshot {
    /// Share of `elapsed` the session thread spent working, or `None` if it
    /// has not run yet. Above ~0.5 the thread is the bottleneck; the
    /// measured figure at 1080p60 is what sizes its reservation.
    pub fn duty_cycle(&self, elapsed: Duration) -> Option<f64> {
        if self.iterations == 0 || elapsed.is_zero() {
            return None;
        }
        Some(self.busy_ns as f64 / elapsed.as_nanos() as f64)
    }

    /// Mean time spent handing a frame to the delivery queue.
    pub fn mean_frame_handoff_ns(&self) -> Option<u64> {
        (self.frame_handoffs > 0).then(|| self.frame_handoff_total_ns / self.frame_handoffs)
    }

    /// Mean length of a stall, or `None` if there were none.
    pub fn mean_stall_ns(&self) -> Option<u64> {
        (self.stalls > 0).then(|| self.stall_total_ns / self.stalls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_below_the_threshold_is_not_a_stall() {
        let stats = DrainStats::default();
        stats.record_pass(
            STALL_THRESHOLD - Duration::from_micros(1),
            Duration::from_micros(50),
            12,
        );
        let snap = stats.snapshot();
        assert_eq!(snap.stalls, 0);
        assert_eq!(snap.stall_max_ns, 0);
        assert_eq!(snap.iterations, 1);
        assert_eq!(snap.queue_depth_max, 12);
    }

    #[test]
    fn stalls_keep_their_worst_and_their_total() {
        let stats = DrainStats::default();
        stats.record_pass(Duration::from_millis(16), Duration::from_micros(200), 4096);
        stats.record_pass(Duration::from_millis(4), Duration::from_micros(100), 1000);
        let snap = stats.snapshot();
        assert_eq!(snap.stalls, 2);
        assert_eq!(snap.stall_max_ns, 16_000_000);
        assert_eq!(snap.stall_total_ns, 20_000_000);
        assert_eq!(snap.mean_stall_ns(), Some(10_000_000));
        assert_eq!(snap.queue_depth_max, 4096, "the high-water mark is kept");
        assert_eq!(snap.busy_ns, 300_000);
    }

    #[test]
    fn duty_cycle_is_busy_time_over_wall_time() {
        let stats = DrainStats::default();
        stats.record_pass(Duration::ZERO, Duration::from_millis(250), 0);
        let snap = stats.snapshot();
        assert_eq!(snap.duty_cycle(Duration::from_secs(1)), Some(0.25));
        assert_eq!(
            DrainSnapshot::default().duty_cycle(Duration::from_secs(1)),
            None,
            "a session that never ran has no duty cycle, not a zero one"
        );
    }

    #[test]
    fn frame_handoffs_report_their_worst_and_their_mean() {
        let stats = DrainStats::default();
        stats.record_frame_handoff(Duration::from_micros(2));
        stats.record_frame_handoff(Duration::from_micros(4));
        let snap = stats.snapshot();
        assert_eq!(snap.frame_handoff_max_ns, 4_000);
        assert_eq!(snap.mean_frame_handoff_ns(), Some(3_000));
        assert_eq!(DrainSnapshot::default().mean_frame_handoff_ns(), None);
    }
}
