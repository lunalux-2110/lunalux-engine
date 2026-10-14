//! Per-sender counters, in the same discipline as [`crate::stats`].
//!
//! packet-model.md rule 3 does not change direction: every frame or packet
//! that does not make it onto the wire increments a named counter. What
//! changes is who is responsible, so the names say so — a frame this
//! session evicted from its own queue is not the same event as a datagram
//! the kernel refused, and the two live in different structs
//! ([`SenderStatsSnapshot`] and the [`TxStatsSnapshot`] it embeds).
//!
//! Two rules inherited verbatim from the receive side:
//!
//! - **The machine/stream split** (M3-04, M4-01). [`SenderStatsSnapshot`]
//!   is a function of the *stream*: send the same frames through the same
//!   code and every field comes back identical. Everything that is a
//!   function of the *machine* — burst boundary error, missed boundaries,
//!   emit duty cycle — is [`TxPacerSnapshot`], read separately through
//!   [`Sender::pacer`](crate::Sender::pacer).
//! - **Lifecycle artifacts are not health signals** (frame-model.md,
//!   ratified 2026-08-17). A frame dropped because the session *stopped*
//!   gets its own counter and stays out of [`SenderStatsSnapshot::drops`].

use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use lunalux_net::{TxPacerSnapshot, TxStatsSnapshot};

use crate::handover::{FrameHandOver, HandOver, HandOverSnapshot};

/// Live sender counters, shared between the session thread that writes
/// most of them, the producer thread that writes the submit ones, and
/// whoever reads them.
#[derive(Debug, Default)]
pub struct SenderStats {
    frames_submitted: AtomicU64,
    frames_sent: AtomicU64,
    frames_dropped_queue_full: AtomicU64,
    frames_dropped_no_session: AtomicU64,
    frames_dropped_at_teardown: AtomicU64,
    frames_sent_at_teardown: AtomicU64,
    slots_skipped: AtomicU64,
    frames_superseded: AtomicU64,
    packets_queued: AtomicU64,
    payload_bytes: AtomicU64,
    packets_dropped_queue_full: AtomicU64,
    packets_dropped_no_buffer: AtomicU64,
    packetize_errors: AtomicU64,
    rtcp_reports: AtomicU64,
    rtcp_dropped: AtomicU64,
    /// Mirror of the TX thread's own counters, refreshed by the session
    /// thread once per frame (not per packet), so one snapshot explains
    /// the whole transmit path — the exact shape `SessionStats` mirrors
    /// `RxStatsSnapshot` in.
    tx: TxMirror,
    /// The pacer's quality figures, mirrored the same way and kept out of
    /// the stream snapshot on purpose. See the module docs.
    pacer: PacerMirror,
    /// When frames reached the session thread against their slots
    /// (MV-22) — a machine-and-producer figure, kept apart as the pacer's
    /// are.
    handover: HandOver,
    /// The sequence number each flow's next packet carries (OBS-22): the
    /// video flow's extended one, and the audio flow's. Where the stream
    /// left off once the session has stopped. Kept out of
    /// [`SenderStatsSnapshot`], which is a function of the stream alone.
    next_sequence: AtomicU32,
    audio_next_sequence: AtomicU32,
}

macro_rules! counter {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        pub fn $name(&self, by: u64) {
            self.$name.fetch_add(by, Ordering::Relaxed);
        }
    };
}

impl SenderStats {
    counter!(
        frames_submitted,
        "Count frames a producer handed to this sender."
    );
    counter!(frames_sent, "Count frames fully packetized and queued.");
    counter!(
        frames_dropped_queue_full,
        "Count frames evicted from the submit queue by a newer one."
    );
    counter!(
        frames_dropped_no_session,
        "Count frames submitted after the session stopped."
    );
    counter!(
        frames_dropped_at_teardown,
        "Count frames still queued when the session stopped."
    );
    counter!(
        frames_sent_at_teardown,
        "Count the one frame in flight, if any, finished at session end."
    );
    counter!(
        slots_skipped,
        "Count frame periods that went by with no frame to send."
    );
    counter!(
        frames_superseded,
        "Count frames a live take passed over for a newer one (LAT-03)."
    );
    counter!(
        packets_queued,
        "Count media datagrams handed to the TX thread (RTCP is counted separately)."
    );
    counter!(
        payload_bytes,
        "Count RTP payload bytes handed to the TX thread."
    );
    counter!(
        packets_dropped_queue_full,
        "Count datagrams given up on because the TX queue stayed full."
    );
    counter!(
        packets_dropped_no_buffer,
        "Count datagrams never built because the packet pool stayed empty."
    );
    counter!(
        packetize_errors,
        "Count payloads that would not build — a geometry/budget bug, not loss."
    );
    counter!(rtcp_reports, "Count RTCP Sender Reports queued.");
    counter!(
        rtcp_dropped,
        "Count Sender Reports that could not be built or queued."
    );

    /// Refresh the mirrored TX counters.
    pub fn set_tx(&self, snapshot: TxStatsSnapshot) {
        self.tx.store(snapshot);
    }

    /// Refresh the mirrored pacing figures.
    pub fn set_pacer(&self, snapshot: TxPacerSnapshot) {
        self.pacer.store(snapshot);
    }

    /// How well the TX thread held its burst boundaries, and what that
    /// cost.
    ///
    /// Deliberately **not** part of [`SenderStatsSnapshot`], for the
    /// reason `SessionStats::drain` is not part of
    /// `SessionStatsSnapshot`: two machines sending the same stream must
    /// produce identical stream counters and different pacing ones.
    pub fn pacer(&self) -> TxPacerSnapshot {
        self.pacer.load()
    }

    pub(crate) fn handover_record(&self, frame: FrameHandOver, burst_period_ns: u64) {
        self.handover.record(frame, burst_period_ns);
    }

    /// The video flow's next packet will carry `ext_seq` (OBS-22).
    pub(crate) fn set_next_sequence(&self, ext_seq: u32) {
        self.next_sequence.store(ext_seq, Ordering::Relaxed);
    }

    /// The audio flow's next packet will carry `sequence` (OBS-22).
    pub(crate) fn set_audio_next_sequence(&self, sequence: u16) {
        self.audio_next_sequence
            .store(u32::from(sequence), Ordering::Relaxed);
    }

    /// The extended sequence number the video flow's next packet carries —
    /// once the session has stopped, where it left off (OBS-22).
    pub fn next_sequence(&self) -> u32 {
        self.next_sequence.load(Ordering::Relaxed)
    }

    /// The RTP sequence number the audio flow's next packet carries, as
    /// [`Self::next_sequence`] is the video's.
    pub fn audio_next_sequence(&self) -> u16 {
        self.audio_next_sequence.load(Ordering::Relaxed) as u16
    }

    /// An audio packet built `lead_ns` before it departs (OBS-19).
    pub(crate) fn audio_lead(&self, lead_ns: u64) {
        self.handover.record_audio(lead_ns);
    }

    /// When the producer's frames reached the session thread, against the
    /// slots they went out in (MV-22). Kept out of
    /// [`SenderStatsSnapshot`] for [`Self::pacer`]'s reason.
    pub fn handover(&self) -> HandOverSnapshot {
        self.handover.snapshot()
    }

    /// A consistent-enough view for reporting. Counters are read one at a
    /// time, so a snapshot taken mid-frame can show a packet counted in
    /// one place and not yet the other; no count is ever lost.
    pub fn snapshot(&self) -> SenderStatsSnapshot {
        SenderStatsSnapshot {
            frames_submitted: self.frames_submitted.load(Ordering::Relaxed),
            frames_sent: self.frames_sent.load(Ordering::Relaxed),
            frames_dropped_queue_full: self.frames_dropped_queue_full.load(Ordering::Relaxed),
            frames_dropped_no_session: self.frames_dropped_no_session.load(Ordering::Relaxed),
            frames_dropped_at_teardown: self.frames_dropped_at_teardown.load(Ordering::Relaxed),
            frames_sent_at_teardown: self.frames_sent_at_teardown.load(Ordering::Relaxed),
            slots_skipped: self.slots_skipped.load(Ordering::Relaxed),
            frames_superseded: self.frames_superseded.load(Ordering::Relaxed),
            packets_queued: self.packets_queued.load(Ordering::Relaxed),
            payload_bytes: self.payload_bytes.load(Ordering::Relaxed),
            packets_dropped_queue_full: self.packets_dropped_queue_full.load(Ordering::Relaxed),
            packets_dropped_no_buffer: self.packets_dropped_no_buffer.load(Ordering::Relaxed),
            packetize_errors: self.packetize_errors.load(Ordering::Relaxed),
            rtcp_reports: self.rtcp_reports.load(Ordering::Relaxed),
            rtcp_dropped: self.rtcp_dropped.load(Ordering::Relaxed),
            tx: self.tx.load(),
        }
    }
}

/// A read of [`SenderStats`] at one moment.
///
/// Field names are API, exactly as `SessionStatsSnapshot`'s and
/// `TxStatsSnapshot`'s are: renaming one is a breaking change that updates
/// its consumers in the same commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderStatsSnapshot {
    /// Frames a producer handed to this sender and this sender accepted.
    /// A frame refused by a full queue is not counted here — it was
    /// handed straight back.
    pub frames_submitted: u64,
    /// Frames fully packetized and handed to the TX thread.
    pub frames_sent: u64,
    /// Frames evicted from the submit queue to make room for a newer one:
    /// the producer is outrunning the media clock. Newest-wins, because a
    /// live source that falls behind should send the current picture
    /// rather than crawl through a backlog.
    pub frames_dropped_queue_full: u64,
    /// Frames submitted after the session thread had stopped.
    pub frames_dropped_no_session: u64,
    /// Frames still queued when the session was told to stop. A lifecycle
    /// artifact, not a health signal — see the module docs.
    pub frames_dropped_at_teardown: u64,
    /// The one frame, if any, that was mid-packetization when the session
    /// was told to stop and was finished rather than abandoned. The
    /// sender-side mirror of reassembly policy 7, and a lifecycle
    /// artifact for the same reason.
    pub frames_sent_at_teardown: u64,
    /// Frame periods that went by with no frame to send. The media clock
    /// keeps its grid across one of these — a starved sender skips a
    /// frame, it does not slow down — so a receiver sees a missing frame,
    /// not a rate change.
    pub slots_skipped: u64,
    /// Frames a live take passed over for a newer one waiting behind them
    /// (LAT-03, [`TakeMode::Live`](crate::TakeMode::Live)): the picture the
    /// producer has now goes out, not the one before — and the first
    /// sixteen frames, which a live take watches to place its grid rather
    /// than sends. Zero for a queued take. Not a health signal: like a
    /// skipped slot, it is the producer's timing against the slots.
    pub frames_superseded: u64,
    /// Media datagrams handed to the TX thread. Sender Reports are
    /// counted separately in [`rtcp_reports`](Self::rtcp_reports) but
    /// ride the same thread, so a session that lost nothing has
    /// `packets_queued + rtcp_reports == tx.packets`. What became of
    /// them afterwards is [`tx`](Self::tx)'s business.
    pub packets_queued: u64,
    /// RTP payload bytes in those datagrams (headers excluded), which is
    /// also what the Sender Reports' octet count reports.
    pub payload_bytes: u64,
    /// Datagrams built and then given up on because the TX queue stayed
    /// full past the retry budget. Real loss: the packet existed.
    pub packets_dropped_queue_full: u64,
    /// Datagrams never built because the packet pool stayed empty past
    /// the retry budget. Also real loss: a frame with a hole in it.
    pub packets_dropped_no_buffer: u64,
    /// Payloads that would not build at all. Zero unless the geometry and
    /// the payload budget disagree, which configuration validation is
    /// supposed to have caught.
    pub packetize_errors: u64,
    /// RTCP Sender Reports queued for transmission.
    pub rtcp_reports: u64,
    /// Sender Reports that could not be built or queued.
    pub rtcp_dropped: u64,
    /// The TX thread's own counters, mirrored: what was actually sent,
    /// what the kernel refused, and how much of it left late.
    pub tx: TxStatsSnapshot,
}

impl SenderStatsSnapshot {
    /// Frames lost to this sender's own backpressure — the health
    /// question. Teardown artifacts are deliberately not in it.
    pub fn frames_dropped(&self) -> u64 {
        self.frames_dropped_queue_full + self.frames_dropped_no_session
    }

    /// Datagrams this session built or should have built and never got
    /// onto the wire, from every cause at either layer.
    pub fn packets_dropped(&self) -> u64 {
        self.packets_dropped_queue_full + self.packets_dropped_no_buffer + self.tx.drops()
    }

    /// Whether anything at all was lost that a healthy sender would not
    /// lose. The sender-side twin of Probe's `has_unexplained_drops`, and
    /// the same reading of the lifecycle rule: a frame dropped at
    /// teardown, or a frame period skipped because the producer had
    /// nothing to send, is not this sender misbehaving.
    pub fn has_unexplained_drops(&self) -> bool {
        self.frames_dropped() > 0
            || self.packets_dropped() > 0
            || self.packetize_errors > 0
            || self.rtcp_dropped > 0
    }
}

/// Mirrors [`TxStatsSnapshot`] in atomics so a monitoring thread can read
/// the transmit path's counters without holding the `TxSender`, which
/// belongs to the session thread.
///
/// Shared with the compressed sender's counters (OBS-10), for the reason
/// `stats::RxMirror` is shared by the receive paths: one transmit path,
/// one mirror of it.
#[derive(Debug, Default)]
pub(crate) struct TxMirror {
    packets: AtomicU64,
    bytes: AtomicU64,
    packets_late: AtomicU64,
    late_ns_total: AtomicU64,
    late_ns_max: AtomicU64,
    drops_send_blocked: AtomicU64,
    drops_send_error: AtomicU64,
    /// The errno behind the most recent send error, mirrored so a
    /// consumer of this crate never has to reach into `lunalux-net` for
    /// the one number that says *why* (C-08).
    last_send_errno: AtomicI32,
    drops_unknown_flow: AtomicU64,
    drops_shutdown: AtomicU64,
    queue_full: AtomicU64,
    pool_exhausted: AtomicU64,
}

impl TxMirror {
    pub(crate) fn store(&self, s: TxStatsSnapshot) {
        self.packets.store(s.packets, Ordering::Relaxed);
        self.bytes.store(s.bytes, Ordering::Relaxed);
        self.packets_late.store(s.packets_late, Ordering::Relaxed);
        self.late_ns_total.store(s.late_ns_total, Ordering::Relaxed);
        self.late_ns_max.store(s.late_ns_max, Ordering::Relaxed);
        self.drops_send_blocked
            .store(s.drops_send_blocked, Ordering::Relaxed);
        self.drops_send_error
            .store(s.drops_send_error, Ordering::Relaxed);
        self.last_send_errno
            .store(s.last_send_errno, Ordering::Relaxed);
        self.drops_unknown_flow
            .store(s.drops_unknown_flow, Ordering::Relaxed);
        self.drops_shutdown
            .store(s.drops_shutdown, Ordering::Relaxed);
        self.queue_full.store(s.queue_full, Ordering::Relaxed);
        self.pool_exhausted
            .store(s.pool_exhausted, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> TxStatsSnapshot {
        TxStatsSnapshot {
            packets: self.packets.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            packets_late: self.packets_late.load(Ordering::Relaxed),
            late_ns_total: self.late_ns_total.load(Ordering::Relaxed),
            late_ns_max: self.late_ns_max.load(Ordering::Relaxed),
            drops_send_blocked: self.drops_send_blocked.load(Ordering::Relaxed),
            drops_send_error: self.drops_send_error.load(Ordering::Relaxed),
            last_send_errno: self.last_send_errno.load(Ordering::Relaxed),
            drops_unknown_flow: self.drops_unknown_flow.load(Ordering::Relaxed),
            drops_shutdown: self.drops_shutdown.load(Ordering::Relaxed),
            queue_full: self.queue_full.load(Ordering::Relaxed),
            pool_exhausted: self.pool_exhausted.load(Ordering::Relaxed),
        }
    }
}

/// The same trick for [`TxPacerSnapshot`].
#[derive(Debug, Default)]
pub(crate) struct PacerMirror {
    burst_period_ns: AtomicU64,
    spin_margin_ns: AtomicU64,
    bursts: AtomicU64,
    bursts_with_packets: AtomicU64,
    burst_packets_max: AtomicU64,
    missed_boundaries: AtomicU64,
    boundary_error_ns_total: AtomicU64,
    boundary_error_ns_max: AtomicU64,
    emit_ns_total: AtomicU64,
    emit_ns_max: AtomicU64,
    send_calls: AtomicU64,
    sleeps_skipped: AtomicU64,
    reservation_checks: AtomicU64,
    reservation_lost: AtomicU64,
    spin_iterations: AtomicU64,
    spin_ns: AtomicU64,
}

impl PacerMirror {
    pub(crate) fn store(&self, s: TxPacerSnapshot) {
        self.burst_period_ns
            .store(s.burst_period_ns, Ordering::Relaxed);
        self.spin_margin_ns
            .store(s.spin_margin_ns, Ordering::Relaxed);
        self.bursts.store(s.bursts, Ordering::Relaxed);
        self.bursts_with_packets
            .store(s.bursts_with_packets, Ordering::Relaxed);
        self.burst_packets_max
            .store(s.burst_packets_max, Ordering::Relaxed);
        self.missed_boundaries
            .store(s.missed_boundaries, Ordering::Relaxed);
        self.boundary_error_ns_total
            .store(s.boundary_error_ns_total, Ordering::Relaxed);
        self.boundary_error_ns_max
            .store(s.boundary_error_ns_max, Ordering::Relaxed);
        self.emit_ns_total.store(s.emit_ns_total, Ordering::Relaxed);
        self.emit_ns_max.store(s.emit_ns_max, Ordering::Relaxed);
        self.send_calls.store(s.send_calls, Ordering::Relaxed);
        self.sleeps_skipped
            .store(s.sleeps_skipped, Ordering::Relaxed);
        self.reservation_checks
            .store(s.reservation_checks, Ordering::Relaxed);
        self.reservation_lost
            .store(s.reservation_lost, Ordering::Relaxed);
        self.spin_iterations
            .store(s.spin_iterations, Ordering::Relaxed);
        self.spin_ns.store(s.spin_ns, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> TxPacerSnapshot {
        TxPacerSnapshot {
            burst_period_ns: self.burst_period_ns.load(Ordering::Relaxed),
            spin_margin_ns: self.spin_margin_ns.load(Ordering::Relaxed),
            bursts: self.bursts.load(Ordering::Relaxed),
            bursts_with_packets: self.bursts_with_packets.load(Ordering::Relaxed),
            burst_packets_max: self.burst_packets_max.load(Ordering::Relaxed),
            missed_boundaries: self.missed_boundaries.load(Ordering::Relaxed),
            boundary_error_ns_total: self.boundary_error_ns_total.load(Ordering::Relaxed),
            boundary_error_ns_max: self.boundary_error_ns_max.load(Ordering::Relaxed),
            emit_ns_total: self.emit_ns_total.load(Ordering::Relaxed),
            emit_ns_max: self.emit_ns_max.load(Ordering::Relaxed),
            send_calls: self.send_calls.load(Ordering::Relaxed),
            sleeps_skipped: self.sleeps_skipped.load(Ordering::Relaxed),
            reservation_checks: self.reservation_checks.load(Ordering::Relaxed),
            reservation_lost: self.reservation_lost.load(Ordering::Relaxed),
            spin_iterations: self.spin_iterations.load(Ordering::Relaxed),
            spin_ns: self.spin_ns.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_sender_has_nothing_to_explain() {
        let stats = SenderStats::default();
        let snapshot = stats.snapshot();
        assert_eq!(snapshot, SenderStatsSnapshot::default());
        assert!(!snapshot.has_unexplained_drops());
    }

    /// The lifecycle rule, asserted rather than described: stopping a
    /// session must never make it look unhealthy.
    #[test]
    fn teardown_artifacts_and_starved_slots_are_not_drops() {
        let stats = SenderStats::default();
        stats.frames_dropped_at_teardown(3);
        stats.frames_sent_at_teardown(1);
        stats.slots_skipped(12);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.frames_dropped(), 0);
        assert_eq!(snapshot.packets_dropped(), 0);
        assert!(!snapshot.has_unexplained_drops());
        assert_eq!(snapshot.frames_dropped_at_teardown, 3);
        assert_eq!(snapshot.slots_skipped, 12);

        stats.frames_dropped_queue_full(1);
        assert!(stats.snapshot().has_unexplained_drops());
    }

    #[test]
    fn the_transmit_counters_are_mirrored_whole() {
        let stats = SenderStats::default();
        let tx = TxStatsSnapshot {
            packets: 11_664_000,
            bytes: 14_230_080_000,
            packets_late: 7,
            late_ns_total: 700,
            late_ns_max: 250,
            drops_send_blocked: 1,
            drops_send_error: 2,
            // EPERM, spelled out rather than pulled in through a new
            // dependency: this test only needs a non-zero errno to prove
            // the mirror carries it whole.
            last_send_errno: 1,
            drops_unknown_flow: 3,
            drops_shutdown: 4,
            queue_full: 5,
            pool_exhausted: 6,
        };
        stats.set_tx(tx);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.tx, tx);
        // A drop at either layer is a drop, and they add up.
        assert_eq!(snapshot.packets_dropped(), tx.drops());
        assert!(snapshot.has_unexplained_drops());
    }

    #[test]
    fn the_pacing_figures_are_mirrored_but_kept_out_of_the_stream_snapshot() {
        let stats = SenderStats::default();
        let pacer = TxPacerSnapshot {
            burst_period_ns: 1_000_000,
            spin_margin_ns: 50_000,
            bursts: 45_005,
            bursts_with_packets: 45_001,
            burst_packets_max: 300,
            missed_boundaries: 0,
            boundary_error_ns_total: 12_000,
            boundary_error_ns_max: 2_375,
            emit_ns_total: 26_000_000_000,
            emit_ns_max: 904_000,
            send_calls: 210_000,
            // Non-zero on purpose: these four are the P-06 mechanism
            // counters, and a mirror that silently dropped one of them
            // would leave a run's diagnosis reading "healthy" for the
            // exact reason the sender was not.
            sleeps_skipped: 9,
            reservation_checks: 45,
            reservation_lost: 2,
            spin_iterations: 2_400_000,
            spin_ns: 45_000_000,
        };
        stats.set_pacer(pacer);
        assert_eq!(stats.pacer(), pacer);
        // The derived figure the thermal question is read off, through the
        // mirror rather than from the struct it came from.
        assert_eq!(
            stats.pacer().spin_turns_per_us(),
            Some(2_400_000.0 * 1_000.0 / 45_000_000.0)
        );
        // Nothing machine-shaped leaked into the stream snapshot: it is
        // still exactly the default plus whatever the stream did.
        assert_eq!(stats.snapshot(), SenderStatsSnapshot::default());
    }
}
