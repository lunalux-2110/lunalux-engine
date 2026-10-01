//! When a producer's frames reach the sender, against the slots they are
//! sent in (MV-22).
//!
//! A packet the pacer counts late can have been late in either of two
//! places, and they have different fixes:
//!
//! - **Handed over late.** The frame reached the session thread so close to
//!   its slot — or packetizing it waited so long on a full queue — that a
//!   packet was queued after the moment it should have left. Nothing the
//!   pacer does can recover that; the fix is upstream.
//! - **Left late.** The packet was queued in time and the pacer did not get
//!   it out by its departure: a missed boundary, a slow send call, a
//!   preempted thread. That is [`TxPacerSnapshot`](lunalux_net::TxPacerSnapshot)'s
//!   business.
//!
//! These counters answer the first question from the session thread's own
//! clock readings: one when it takes a frame, one when the frame's last
//! packet is queued. Two clock reads a frame, never one a packet.
//!
//! **And how long the frame waited before that** (LAT-02): how many frames
//! were still queued behind it when it was taken. A producer that hands over
//! one frame a period and a sender that takes one a slot leave a backlog
//! exactly where it is — nothing between two equal rates drains it — so a
//! frame with `k` behind it was handed over about `k` frame periods before
//! it was taken. The mean of that is the queue's share of the latency, in
//! frames, with no second clock and no stamp on the frame.
//!
//! A function of the machine and the producer, not of the stream, so it is
//! read apart from the stream snapshot — the pacer's rule (sender_stats.rs).

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Live hand-over counters, written by the session thread once a frame.
#[derive(Debug)]
pub(crate) struct HandOver {
    frames: AtomicU64,
    /// Summed lead of each frame against the slot it went out in,
    /// nanoseconds.
    lead_ns_total: AtomicU64,
    lead_ns_min: AtomicI64,
    /// Frames taken less than a burst period before their slot began.
    frames_tight: AtomicU64,
    /// Frames that reached the session thread after the slot they were
    /// due in had begun, and went out a slot (or more) later.
    frames_after_slot: AtomicU64,
    /// Frames whose first packet was queued after it was due.
    frames_first_late: AtomicU64,
    /// Frames whose last packet was queued after it was due.
    frames_last_late: AtomicU64,
    /// The worst of those, nanoseconds after the last packet was due.
    last_late_ns_max: AtomicU64,
    /// Time the session thread spent waiting on a full queue or an empty
    /// packet pool, nanoseconds.
    backpressure_ns_total: AtomicU64,
    /// Summed frames still queued behind each frame when it was taken.
    backlog_total: AtomicU64,
}

impl Default for HandOver {
    fn default() -> Self {
        Self {
            frames: AtomicU64::new(0),
            lead_ns_total: AtomicU64::new(0),
            lead_ns_min: AtomicI64::new(i64::MAX),
            frames_tight: AtomicU64::new(0),
            frames_after_slot: AtomicU64::new(0),
            frames_first_late: AtomicU64::new(0),
            frames_last_late: AtomicU64::new(0),
            last_late_ns_max: AtomicU64::new(0),
            backpressure_ns_total: AtomicU64::new(0),
            backlog_total: AtomicU64::new(0),
        }
    }
}

/// One frame's hand-over, as the session thread saw it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameHandOver {
    /// The slot it went out in minus the moment it was taken.
    pub lead_ns: i64,
    /// Whether it missed the slot it was first due in.
    pub after_slot: bool,
    /// The moment its first packet was queued minus that packet's
    /// departure. Positive is late.
    pub first_behind_ns: i64,
    /// The same for its last packet.
    pub last_behind_ns: i64,
    /// Time spent waiting on a full queue or empty pool for this frame.
    pub backpressure_ns: u64,
    /// Frames still queued behind this one when it was taken (LAT-02).
    pub backlog: u32,
}

impl HandOver {
    pub(crate) fn record(&self, frame: FrameHandOver, burst_period_ns: u64) {
        let relaxed = Ordering::Relaxed;
        self.frames.fetch_add(1, relaxed);
        self.lead_ns_total
            .fetch_add(frame.lead_ns.max(0) as u64, relaxed);
        self.lead_ns_min.fetch_min(frame.lead_ns, relaxed);
        if frame.lead_ns < burst_period_ns as i64 {
            self.frames_tight.fetch_add(1, relaxed);
        }
        if frame.after_slot {
            self.frames_after_slot.fetch_add(1, relaxed);
        }
        if frame.first_behind_ns > 0 {
            self.frames_first_late.fetch_add(1, relaxed);
        }
        if frame.last_behind_ns > 0 {
            self.frames_last_late.fetch_add(1, relaxed);
            self.last_late_ns_max
                .fetch_max(frame.last_behind_ns as u64, relaxed);
        }
        self.backpressure_ns_total
            .fetch_add(frame.backpressure_ns, relaxed);
        self.backlog_total
            .fetch_add(u64::from(frame.backlog), relaxed);
    }

    pub(crate) fn snapshot(&self) -> HandOverSnapshot {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let frames = get(&self.frames);
        HandOverSnapshot {
            frames,
            lead_ns_total: get(&self.lead_ns_total),
            lead_ns_min: match frames {
                0 => 0,
                _ => self.lead_ns_min.load(Ordering::Relaxed),
            },
            frames_tight: get(&self.frames_tight),
            frames_after_slot: get(&self.frames_after_slot),
            frames_first_late: get(&self.frames_first_late),
            frames_last_late: get(&self.frames_last_late),
            last_late_ns_max: get(&self.last_late_ns_max),
            backpressure_ns_total: get(&self.backpressure_ns_total),
            backlog_total: get(&self.backlog_total),
        }
    }
}

/// When a sender's frames reached it, against their slots (MV-22). See the
/// module docs for what this separates from the pacer's own figures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HandOverSnapshot {
    /// Frames taken and packetized.
    pub frames: u64,
    /// Summed lead of each frame against the slot it went out in,
    /// nanoseconds: how long before its first packet was due the session
    /// thread had it.
    pub lead_ns_total: u64,
    /// The smallest lead, nanoseconds. Zero before the first frame.
    pub lead_ns_min: i64,
    /// Frames taken less than one burst period before their slot — the
    /// frames whose first packets are at risk before the pacer is
    /// involved.
    pub frames_tight: u64,
    /// Frames that arrived after the slot they were due in had begun and
    /// went out in a later one. Each is at least one of the sender's
    /// skipped slots.
    pub frames_after_slot: u64,
    /// Frames whose first packet was queued after it was due to leave.
    pub frames_first_late: u64,
    /// Frames whose last packet was queued after it was due to leave:
    /// packetizing, or waiting on the queue, fell behind the wire.
    pub frames_last_late: u64,
    /// The worst of those, nanoseconds.
    pub last_late_ns_max: u64,
    /// Time the session thread spent waiting on a full TX queue or an
    /// empty packet pool, nanoseconds.
    pub backpressure_ns_total: u64,
    /// Summed frames still queued behind each frame when it was taken
    /// (LAT-02). Over `frames`, the queue's share of the latency in frame
    /// periods — see the module docs.
    pub backlog_total: u64,
}

impl HandOverSnapshot {
    /// Mean lead against the slot, milliseconds.
    pub fn lead_mean_ms(&self) -> f64 {
        match self.frames {
            0 => 0.0,
            n => self.lead_ns_total as f64 / n as f64 / 1e6,
        }
    }

    /// Mean frames queued behind a frame when it was taken: how many frame
    /// periods it waited in the queue (LAT-02).
    pub fn backlog_mean(&self) -> f64 {
        match self.frames {
            0 => 0.0,
            n => self.backlog_total as f64 / n as f64,
        }
    }

    /// One line for a closing report.
    pub fn line(&self) -> String {
        format!(
            "hand-over: {} frames, lead to slot {:.3} ms mean / {:.3} min, {} within a burst \
             of their slot, {} after their slot; first packet queued late on {}, last on {} \
             (worst {:.3} ms); {:.1} ms waiting on the queue; {:.2} frames queued behind \
             each when taken",
            self.frames,
            self.lead_mean_ms(),
            self.lead_ns_min as f64 / 1e6,
            self.frames_tight,
            self.frames_after_slot,
            self.frames_first_late,
            self.frames_last_late,
            self.last_late_ns_max as f64 / 1e6,
            self.backpressure_ns_total as f64 / 1e6,
            self.backlog_mean(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_recorded_once_and_read_back() {
        let handover = HandOver::default();
        assert_eq!(handover.snapshot(), HandOverSnapshot::default());
        let frame = |lead_ns, last_behind_ns| FrameHandOver {
            lead_ns,
            after_slot: false,
            first_behind_ns: -1,
            last_behind_ns,
            backpressure_ns: 10,
            backlog: 3,
        };
        handover.record(frame(4_000_000, -5), 1_000_000);
        handover.record(frame(500_000, 2_000_000), 1_000_000);
        let s = handover.snapshot();
        assert_eq!(s.frames, 2);
        assert_eq!(s.lead_ns_min, 500_000);
        assert_eq!(s.frames_tight, 1);
        assert_eq!(s.frames_last_late, 1);
        assert_eq!(s.last_late_ns_max, 2_000_000);
        assert_eq!(s.backpressure_ns_total, 20);
        assert!((s.lead_mean_ms() - 2.25).abs() < 1e-9);
        assert_eq!(s.backlog_total, 6);
        assert!((s.backlog_mean() - 3.0).abs() < 1e-9);
        assert!(s.line().contains("2 frames"), "{}", s.line());
    }
}
