//! Per-audio-session counters, in the same discipline as [`crate::stats`].
//!
//! packet-model.md rule 3 does not change essence: every packet that does
//! not reach a consumer increments a named counter. What changes is what
//! the names can mean, because 2110-30 gives a receiver much less to work
//! with — there is no marker bit, no payload header and no frame, so the
//! only structural claim a packet makes is its length, and the only
//! evidence of loss is a gap in a 16-bit sequence counter.
//!
//! Three of the receive side's ratified policies carry over unchanged, and
//! they are the reason this file exists rather than a second set of ad-hoc
//! numbers:
//!
//! - **Lifecycle artifacts are not health signals** (frame-model.md). A
//!   packet missing because the session was still *joining* is
//!   [`AudioSessionStatsSnapshot::packets_lost_at_join`], never
//!   `packets_lost` — the group join, the tap and the session thread do not
//!   go live on one instant (M4-15), and that is as true of an audio flow
//!   as of a video one.
//! - **Nothing is discarded silently.** Every path a packet can take that
//!   is not "delivered" has a name here.
//! - **A reordered packet un-counts the loss it was counted as.**
//!   `st2110_core::audio::PacketTracker` reports when a late packet fills a
//!   gap it had already charged, and [`packets_recovered`] is where that
//!   goes, so [`packets_lost_net`] is the number a health check reads
//!   rather than one a reader has to compute from two.
//!
//! [`packets_recovered`]: AudioSessionStatsSnapshot::packets_recovered
//! [`packets_lost_net`]: AudioSessionStatsSnapshot::packets_lost_net

use std::sync::atomic::{AtomicU64, Ordering};

use lunalux_net::RxStatsSnapshot;

use crate::latency::{LatencyHistogram, LatencySnapshot};
use crate::stats::RxMirror;

/// Live audio-session counters, shared between the session thread that
/// writes them and whoever reads them.
#[derive(Debug, Default)]
pub struct AudioSessionStats {
    packets_delivered: AtomicU64,
    packets_ignored_flow: AtomicU64,
    packets_wrong_payload_type: AtomicU64,
    packets_duplicate: AtomicU64,
    packets_reordered: AtomicU64,
    packets_recovered: AtomicU64,
    packets_lost: AtomicU64,
    packets_lost_at_join: AtomicU64,
    loss_events: AtomicU64,
    parse_errors_rtp: AtomicU64,
    payload_errors: AtomicU64,
    packets_dropped_no_buffer: AtomicU64,
    packets_dropped_consumer: AtomicU64,
    sequence_resyncs: AtomicU64,
    sample_frames_delivered: AtomicU64,
    /// Mirror of the packet source's counters, refreshed once per drain
    /// cycle — the same shape `SessionStats` mirrors `RxStatsSnapshot` in,
    /// so one snapshot explains the whole receive path.
    rx: RxMirror,
    /// Arrival→delivery latency, one sample per delivered packet.
    latency: LatencyHistogram,
}

macro_rules! counter {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        pub fn $name(&self, by: u64) {
            self.$name.fetch_add(by, Ordering::Relaxed);
        }
    };
}

impl AudioSessionStats {
    counter!(packets_delivered, "Count packets handed to the consumer.");
    counter!(
        packets_ignored_flow,
        "Count packets that arrived on a flow this session does not serve."
    );
    counter!(
        packets_wrong_payload_type,
        "Count packets whose RTP payload type is not the one the SDP declared."
    );
    counter!(packets_duplicate, "Count packets already accounted for.");
    counter!(
        packets_reordered,
        "Count packets that arrived behind the highest sequence number seen, but within the \
         reorder window — late, not lost, and still usable audio."
    );
    counter!(
        packets_recovered,
        "Count late packets that filled a gap already charged as loss. Subtracted from \
         packets_lost by `packets_lost_net`, so a network that merely reorders does not read as \
         one that loses."
    );
    counter!(packets_lost, "Count packets detected missing.");
    counter!(
        packets_lost_at_join,
        "Count packets detected missing while the session was still joining (M4-15): a lifecycle \
         artifact, not a health signal, exactly as on the video side."
    );
    counter!(loss_events, "Count distinct gaps detected.");
    counter!(
        parse_errors_rtp,
        "Count datagrams whose RTP header would not parse."
    );
    counter!(
        payload_errors,
        "Count payloads that are not a whole number of sample frames of the declared format — a \
         sender/description mismatch, not packet loss."
    );
    counter!(
        packets_dropped_no_buffer,
        "Count packets dropped because the buffer pool was empty."
    );
    counter!(
        packets_dropped_consumer,
        "Count delivered packets the consumer never saw (queue full or gone)."
    );
    counter!(
        sequence_resyncs,
        "Count sequence-space restarts (sender restart, SSRC reuse)."
    );
    counter!(
        sample_frames_delivered,
        "Count sample frames handed to the consumer — the audio equivalent of a frame count, and \
         what a duration is computed from."
    );

    /// Refresh the mirrored packet-source counters.
    pub fn set_rx(&self, snapshot: RxStatsSnapshot) {
        self.rx.store(snapshot);
    }

    /// Record one packet's arrival→delivery time, in nanoseconds.
    pub fn record_latency_ns(&self, ns: u64) {
        self.latency.record(ns);
    }

    /// A consistent-enough view for reporting. Counters are read one at a
    /// time, so a snapshot taken mid-packet can show a packet counted in
    /// one place and not yet the other; no count is ever lost.
    pub fn snapshot(&self) -> AudioSessionStatsSnapshot {
        AudioSessionStatsSnapshot {
            packets_delivered: self.packets_delivered.load(Ordering::Relaxed),
            packets_ignored_flow: self.packets_ignored_flow.load(Ordering::Relaxed),
            packets_wrong_payload_type: self.packets_wrong_payload_type.load(Ordering::Relaxed),
            packets_duplicate: self.packets_duplicate.load(Ordering::Relaxed),
            packets_reordered: self.packets_reordered.load(Ordering::Relaxed),
            packets_recovered: self.packets_recovered.load(Ordering::Relaxed),
            packets_lost: self.packets_lost.load(Ordering::Relaxed),
            packets_lost_at_join: self.packets_lost_at_join.load(Ordering::Relaxed),
            loss_events: self.loss_events.load(Ordering::Relaxed),
            parse_errors_rtp: self.parse_errors_rtp.load(Ordering::Relaxed),
            payload_errors: self.payload_errors.load(Ordering::Relaxed),
            packets_dropped_no_buffer: self.packets_dropped_no_buffer.load(Ordering::Relaxed),
            packets_dropped_consumer: self.packets_dropped_consumer.load(Ordering::Relaxed),
            sequence_resyncs: self.sequence_resyncs.load(Ordering::Relaxed),
            sample_frames_delivered: self.sample_frames_delivered.load(Ordering::Relaxed),
            rx: self.rx.load(),
            latency: self.latency.snapshot(),
        }
    }
}

/// A read of [`AudioSessionStats`] at one moment.
///
/// Field names are API, exactly as `SessionStatsSnapshot`'s are: renaming
/// one is a breaking change that updates its consumers in the same commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioSessionStatsSnapshot {
    /// Packets handed to the consumer.
    pub packets_delivered: u64,
    /// Packets for another flow on a shared packet source: not loss.
    pub packets_ignored_flow: u64,
    /// Packets whose RTP payload type is not this session's.
    pub packets_wrong_payload_type: u64,
    /// Packets whose sequence number had already been accounted for.
    pub packets_duplicate: u64,
    /// Packets that arrived out of order but within the reorder window.
    /// Not loss; a network-health signal.
    pub packets_reordered: u64,
    /// Of those, the ones that filled a gap already charged as loss. See
    /// [`packets_lost_net`](Self::packets_lost_net).
    pub packets_recovered: u64,
    /// Packets detected missing (summed sequence gaps), before recovery.
    pub packets_lost: u64,
    /// Packets detected missing while the session was still joining
    /// (M4-15): a lifecycle artifact, excluded from `packets_lost` for the
    /// same reason as on the video side — a consumer asking "is this
    /// stream healthy?" must not have to subtract our own startup first.
    pub packets_lost_at_join: u64,
    /// Distinct gaps behind `packets_lost` (and `packets_lost_at_join`).
    pub loss_events: u64,
    /// Datagrams that were not parseable RTP.
    pub parse_errors_rtp: u64,
    /// Payloads that were not a whole number of sample frames of the
    /// declared format: a sender/SDP mismatch, not packet loss. The audio
    /// counterpart of `placement_errors`.
    pub payload_errors: u64,
    /// Packets dropped because every pooled buffer was still in use.
    pub packets_dropped_no_buffer: u64,
    /// Packets the consumer never saw: the queue was full (newest-wins) or
    /// the consumer had gone.
    pub packets_dropped_consumer: u64,
    /// Sequence-space restarts seen (sender restart, SSRC reuse).
    pub sequence_resyncs: u64,
    /// Sample frames handed to the consumer.
    pub sample_frames_delivered: u64,
    /// The packet source's own counters, as of the session thread's last
    /// refresh.
    pub rx: RxStatsSnapshot,
    /// Arrival→delivery latency percentiles for this session.
    pub latency: LatencySnapshot,
}

impl AudioSessionStatsSnapshot {
    /// Packets provably gone: detected missing, less the late ones that
    /// turned up after being counted.
    ///
    /// This is the loss figure to read. `packets_lost` on its own is what
    /// was *believed* at the moment each gap was found, which on a
    /// reordering path overstates a network that lost nothing at all.
    pub fn packets_lost_net(&self) -> u64 {
        self.packets_lost.saturating_sub(self.packets_recovered)
    }

    /// Packets this session took off the source and did not deliver.
    pub fn packets_discarded(&self) -> u64 {
        self.packets_ignored_flow
            + self.packets_wrong_payload_type
            + self.packets_duplicate
            + self.parse_errors_rtp
            + self.payload_errors
            + self.packets_dropped_no_buffer
    }

    /// Audio delivered, in nanoseconds, at `sample_rate`. The audio
    /// equivalent of "how many frames did we get".
    pub fn delivered_ns(&self, sample_rate: u32) -> u64 {
        (self.sample_frames_delivered as u128 * 1_000_000_000 / sample_rate.max(1) as u128) as u64
    }

    /// Whether anything happened to this stream that the stream itself
    /// cannot explain — the audio reading of Probe's exit-code policy
    /// (frame-model.md), and what the M5-01a loopback acceptance asserts
    /// is false.
    ///
    /// Excluded on purpose, and for the reasons frame-model.md ratified:
    /// `packets_dropped_consumer` (a sampling consumer is contract-legal),
    /// `packets_lost_at_join` and the reordering counters (a late packet
    /// that arrived is not a lost one).
    pub fn has_unexplained_drops(&self) -> bool {
        self.packets_lost_net() > 0
            || self.parse_errors_rtp > 0
            || self.payload_errors > 0
            || self.packets_dropped_no_buffer > 0
            || self.packets_duplicate > 0
            || self.sequence_resyncs > 0
            || self.rx.drops() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_land_in_the_field_that_bears_their_name() {
        let stats = AudioSessionStats::default();
        stats.packets_delivered(3);
        stats.sample_frames_delivered(144);
        stats.packets_lost(2);
        stats.packets_recovered(1);
        stats.loss_events(1);
        stats.payload_errors(4);

        let s = stats.snapshot();
        assert_eq!(s.packets_delivered, 3);
        assert_eq!(s.sample_frames_delivered, 144);
        assert_eq!(s.packets_lost, 2);
        assert_eq!(s.packets_lost_net(), 1, "one of the two came back");
        assert_eq!(s.payload_errors, 4);
        assert_eq!(s.delivered_ns(48_000), 3_000_000, "144 frames is 3 ms");
    }

    /// The whole point of `packets_recovered`: a path that reorders must
    /// not read as a path that loses.
    #[test]
    fn a_fully_recovered_gap_is_not_loss() {
        let stats = AudioSessionStats::default();
        stats.packets_lost(2);
        stats.packets_reordered(2);
        stats.packets_recovered(2);
        let s = stats.snapshot();
        assert_eq!(s.packets_lost_net(), 0);
        assert!(!s.has_unexplained_drops(), "{s:#?}");
    }

    /// A join transient is not a stream's fault, and a consumer that skips
    /// packets is contract-legal. Neither may fail a health check.
    #[test]
    fn lifecycle_artifacts_are_not_unexplained_drops() {
        let stats = AudioSessionStats::default();
        stats.packets_lost_at_join(40);
        stats.packets_dropped_consumer(9);
        stats.packets_reordered(3);
        assert!(!stats.snapshot().has_unexplained_drops());

        stats.packets_lost(1);
        assert!(
            stats.snapshot().has_unexplained_drops(),
            "loss after the join is the stream's own"
        );
    }

    #[test]
    fn a_payload_that_does_not_fit_the_declaration_fails_the_health_check() {
        let stats = AudioSessionStats::default();
        stats.payload_errors(1);
        assert!(stats.snapshot().has_unexplained_drops());
    }

    #[test]
    fn discards_add_up_to_what_was_taken_and_not_delivered() {
        let stats = AudioSessionStats::default();
        stats.packets_ignored_flow(1);
        stats.packets_wrong_payload_type(2);
        stats.packets_duplicate(3);
        stats.parse_errors_rtp(4);
        stats.payload_errors(5);
        stats.packets_dropped_no_buffer(6);
        assert_eq!(stats.snapshot().packets_discarded(), 21);
    }
}
