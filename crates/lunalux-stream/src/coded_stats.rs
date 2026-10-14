//! Counters for the compressed paths.
//!
//! The same discipline as [`crate::stats`] and [`crate::sender_stats`]:
//! every reason a frame or a packet did not make it has a name, nothing is
//! discarded silently, and the numbers are atomics a sampling thread reads
//! rather than anything the hot path locks.
//!
//! Three numbers exist here that the uncompressed paths have no use for,
//! and they are the ones C-01 promised the panel: **bits**, **packets**,
//! and **encode/decode milliseconds**. A compressed essence's whole
//! argument is a trade — bandwidth and syscalls against GPU time — and a
//! session that could not report both halves of it would be asking to be
//! believed instead of measured.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use lunalux_net::{RxStatsSnapshot, TxStatsSnapshot};

/// Take a counter's value.
fn get(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

/// Add to a counter.
fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// Raise a high-water mark.
fn raise(counter: &AtomicU64, value: u64) {
    let mut current = counter.load(Ordering::Relaxed);
    while value > current {
        match counter.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(seen) => current = seen,
        }
    }
}

/// A duration's total, count and worst case, in nanoseconds.
///
/// Mean *and* worst, because they answer different questions: the mean
/// says whether a machine can sustain the rate at all, and the worst says
/// whether a frame will be late. C-01's table is means; a show floor cares
/// about the other one.
#[derive(Debug, Default)]
pub struct Durations {
    total_ns: AtomicU64,
    count: AtomicU64,
    worst_ns: AtomicU64,
}

impl Durations {
    fn record(&self, ns: u64) {
        add(&self.total_ns, ns);
        add(&self.count, 1);
        raise(&self.worst_ns, ns);
    }

    fn snapshot(&self) -> DurationSnapshot {
        let count = get(&self.count);
        let total_ns = get(&self.total_ns);
        DurationSnapshot {
            count,
            total_ns,
            worst_ns: get(&self.worst_ns),
            mean_ns: total_ns.checked_div(count).unwrap_or(0),
        }
    }

    /// Snapshot **and reset** — what happened since the last time anyone
    /// asked (C-08).
    ///
    /// A cumulative mean cannot show a knee: forty-five minutes of
    /// encoding averaged into one number says nothing about the minute
    /// the machine got hot, which is exactly what the GPU-encode soak of
    /// 2026-09-16 needed and could not get. A worst is worse still — one
    /// bad frame in the first minute hides every later one behind it
    /// forever.
    ///
    /// `swap` rather than load-then-store, so a duration recorded between
    /// the reads is carried into the next interval instead of being lost.
    /// The exception is `worst_ns`: an encode that raises the high-water
    /// mark between the swap below and the next one is attributed to
    /// whichever interval wins the race. That is a diagnostic figure
    /// sampled once a second against encodes arriving sixty times a
    /// second, and paying for a lock on the encode path to tighten it
    /// would cost more than the tightening is worth.
    fn take(&self) -> DurationSnapshot {
        let count = self.count.swap(0, Ordering::Relaxed);
        let total_ns = self.total_ns.swap(0, Ordering::Relaxed);
        DurationSnapshot {
            count,
            total_ns,
            worst_ns: self.worst_ns.swap(0, Ordering::Relaxed),
            mean_ns: total_ns.checked_div(count).unwrap_or(0),
        }
    }
}

/// What [`Durations`] looked like at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DurationSnapshot {
    /// How many were measured.
    pub count: u64,
    pub total_ns: u64,
    pub mean_ns: u64,
    /// The worst single one since the session started.
    pub worst_ns: u64,
}

impl DurationSnapshot {
    /// The mean, in milliseconds — the unit C-01's table is in.
    pub fn mean_ms(&self) -> f64 {
        self.mean_ns as f64 / 1e6
    }

    /// The worst, in milliseconds.
    pub fn worst_ms(&self) -> f64 {
        self.worst_ns as f64 / 1e6
    }
}

/// A compressed sender's counters.
#[derive(Debug, Default)]
pub struct CodedSenderStats {
    frames_sent: AtomicU64,
    frames_dropped_encode: AtomicU64,
    frames_dropped_queue_full: AtomicU64,
    frames_dropped_at_teardown: AtomicU64,
    frames_sent_at_teardown: AtomicU64,
    slots_skipped: AtomicU64,
    slots_deferred: AtomicU64,
    frames_superseded: AtomicU64,
    packets_queued: AtomicU64,
    packets_dropped_no_buffer: AtomicU64,
    packets_dropped_queue_full: AtomicU64,
    coded_bytes: AtomicU64,
    coded_units: AtomicU64,
    units_split: AtomicU64,
    worst_unit_bytes: AtomicU64,
    packetize_errors: AtomicU64,
    /// Whether the planar stage handed to the codec is platform surfaces.
    /// Set once when the session starts; see the snapshot field.
    stage_is_surface: AtomicBool,
    unpack: Durations,
    encode: Durations,
    /// The same encodes as `encode`, counted again and reset every time
    /// [`CodedSenderStats::take_interval`] is called (C-08).
    ///
    /// A second tally rather than a reset of the first, because both
    /// questions are real: "what has this run cost overall" is the
    /// teardown panel's, and "what is it costing *now*" is the one a
    /// thermal knee answers.
    encode_interval: Durations,
    /// The same for the unpack pass (OBS-10): the session thread does
    /// both, one after the other, so whether it keeps up is a question
    /// about their sum — and a host judging that needs both halves for the
    /// same interval.
    unpack_interval: Durations,
    /// The transmit path's own counters, mirrored from the session thread
    /// (OBS-10) exactly as the uncompressed sender mirrors its own — see
    /// [`CodedSenderStatsSnapshot::tx`].
    tx: crate::sender_stats::TxMirror,
    /// The pacer's figures and the hand-over record (MV-22), kept out of
    /// the snapshot as the uncompressed sender keeps them.
    pacer: crate::sender_stats::PacerMirror,
    handover: crate::handover::HandOver,
    /// The extended sequence number the next packet carries (OBS-22) —
    /// once the session has stopped, where the stream left off. Kept out
    /// of the snapshot, which is a function of the stream alone.
    next_sequence: std::sync::atomic::AtomicU32,
}

impl CodedSenderStats {
    /// The next packet will carry `ext_seq` (OBS-22).
    pub(crate) fn set_next_sequence(&self, ext_seq: u32) {
        self.next_sequence
            .store(ext_seq, std::sync::atomic::Ordering::Relaxed);
    }

    /// The extended sequence number the next packet carries — once the
    /// session has stopped, where it left off (OBS-22).
    pub fn next_sequence(&self) -> u32 {
        self.next_sequence
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn frame_sent(&self) {
        add(&self.frames_sent, 1);
    }
    pub(crate) fn frame_dropped_encode(&self) {
        add(&self.frames_dropped_encode, 1);
    }
    pub(crate) fn frames_dropped_queue_full(&self, n: u64) {
        add(&self.frames_dropped_queue_full, n);
    }
    pub(crate) fn frames_dropped_at_teardown(&self, n: u64) {
        add(&self.frames_dropped_at_teardown, n);
    }
    pub(crate) fn frames_sent_at_teardown(&self, n: u64) {
        add(&self.frames_sent_at_teardown, n);
    }
    pub(crate) fn slots_skipped(&self, n: u64) {
        add(&self.slots_skipped, n);
    }
    pub(crate) fn slot_deferred(&self) {
        add(&self.slots_deferred, 1);
    }
    pub(crate) fn frames_superseded(&self, n: u64) {
        add(&self.frames_superseded, n);
    }
    pub(crate) fn packet_queued(&self, coded_len: usize) {
        add(&self.packets_queued, 1);
        add(&self.coded_bytes, coded_len as u64);
    }
    pub(crate) fn packet_dropped_no_buffer(&self) {
        add(&self.packets_dropped_no_buffer, 1);
    }
    pub(crate) fn packet_dropped_queue_full(&self) {
        add(&self.packets_dropped_queue_full, 1);
    }
    pub(crate) fn coded_unit(&self, bytes: usize, split_across: usize) {
        add(&self.coded_units, 1);
        raise(&self.worst_unit_bytes, bytes as u64);
        if split_across > 1 {
            add(&self.units_split, 1);
        }
    }
    pub(crate) fn packetize_error(&self) {
        add(&self.packetize_errors, 1);
    }
    pub(crate) fn stage_is_surface(&self, yes: bool) {
        self.stage_is_surface.store(yes, Ordering::Relaxed);
    }
    pub(crate) fn unpacked(&self, ns: u64) {
        self.unpack.record(ns);
        self.unpack_interval.record(ns);
    }
    /// Refresh the mirrored transmit-path counters.
    pub(crate) fn set_tx(&self, snapshot: TxStatsSnapshot) {
        self.tx.store(snapshot);
    }
    /// Refresh the mirrored pacing figures.
    pub(crate) fn set_pacer(&self, snapshot: lunalux_net::TxPacerSnapshot) {
        self.pacer.store(snapshot);
    }
    pub(crate) fn handover_record(&self, frame: crate::handover::FrameHandOver, burst_ns: u64) {
        self.handover.record(frame, burst_ns);
    }

    /// How well the TX thread held its burst boundaries — the uncompressed
    /// sender's [`SenderStats::pacer`](crate::SenderStats::pacer).
    pub fn pacer(&self) -> lunalux_net::TxPacerSnapshot {
        self.pacer.load()
    }

    /// When frames reached the session thread against their slots (MV-22).
    pub fn handover(&self) -> crate::HandOverSnapshot {
        self.handover.snapshot()
    }

    pub(crate) fn encoded(&self, ns: u64) {
        self.encode.record(ns);
        self.encode_interval.record(ns);
    }

    /// Take the encode figures **for the interval since this was last
    /// called**, resetting them (C-08).
    ///
    /// Called once per periodic tick and nowhere else: two callers would
    /// each see part of the interval and neither would see it whole.
    pub fn take_interval(&self) -> CodedSenderInterval {
        CodedSenderInterval {
            encode: self.encode_interval.take(),
            unpack: self.unpack_interval.take(),
        }
    }

    /// Every counter, as of now.
    pub fn snapshot(&self) -> CodedSenderStatsSnapshot {
        CodedSenderStatsSnapshot {
            frames_sent: get(&self.frames_sent),
            frames_dropped_encode: get(&self.frames_dropped_encode),
            frames_dropped_queue_full: get(&self.frames_dropped_queue_full),
            frames_dropped_at_teardown: get(&self.frames_dropped_at_teardown),
            frames_sent_at_teardown: get(&self.frames_sent_at_teardown),
            slots_skipped: get(&self.slots_skipped),
            slots_deferred: get(&self.slots_deferred),
            frames_superseded: get(&self.frames_superseded),
            packets_queued: get(&self.packets_queued),
            packets_dropped_no_buffer: get(&self.packets_dropped_no_buffer),
            packets_dropped_queue_full: get(&self.packets_dropped_queue_full),
            coded_bytes: get(&self.coded_bytes),
            coded_units: get(&self.coded_units),
            units_split: get(&self.units_split),
            worst_unit_bytes: get(&self.worst_unit_bytes),
            packetize_errors: get(&self.packetize_errors),
            stage_is_surface: self.stage_is_surface.load(Ordering::Relaxed),
            unpack: self.unpack.snapshot(),
            encode: self.encode.snapshot(),
            tx: self.tx.load(),
        }
    }
}

/// What a compressed sender did **in one interval** — the figures a
/// cumulative snapshot cannot give (C-08).
///
/// The GPU-encode soak of 2026-09-16 ran 45 minutes and could report
/// only a teardown mean, so a thermal knee at minute 20 would have been
/// invisible: it is a handful of slow frames averaged against 160,000
/// fast ones. The whole value of this struct is that its numbers are
/// scoped to the seconds since the last tick, so a trend is a column in
/// the run log rather than a thing nobody can recover afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CodedSenderInterval {
    /// Encode milliseconds for this interval alone: mean, worst and the
    /// count they were taken over. Zeroed at every tick.
    pub encode: DurationSnapshot,
    /// Unpack milliseconds for the same interval (OBS-10) — zero for a
    /// planar producer, whose frames are never unpacked. The session thread
    /// spends `encode + unpack` on every frame, so that sum against the
    /// frame period is whether it is keeping up.
    pub unpack: DurationSnapshot,
}

/// A compressed sender's counters at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CodedSenderStatsSnapshot {
    /// Frames put on the wire whole.
    pub frames_sent: u64,
    /// Frames the encoder refused. A health signal: something is wrong
    /// with the frame, the codec or the configuration.
    pub frames_dropped_encode: u64,
    /// Frames evicted from the submit queue because the producer outran
    /// the media clock. Newest-wins, exactly as for an uncompressed
    /// sender.
    pub frames_dropped_queue_full: u64,
    /// Lifecycle artifact, not a health signal (frame-model.md).
    pub frames_dropped_at_teardown: u64,
    /// Lifecycle artifact: the frame that was in flight when the session
    /// was told to stop, finished rather than truncated.
    pub frames_sent_at_teardown: u64,
    /// Frame periods with nothing to send — the *producer* being late,
    /// never a fault of this session.
    pub slots_skipped: u64,
    /// Slots left empty because a frame reached this session with less
    /// lead than its encode needs, and went out whole in the next slot
    /// instead of late in this one (MV-25). Each is one frame period of
    /// latency on the frame it moved, and one frame period with nothing on
    /// the wire. Like `slots_skipped`, the producer's timing and not a
    /// fault of this session.
    pub slots_deferred: u64,
    /// Frames a live take passed over for a newer one waiting behind them
    /// (LAT-03, [`TakeMode::Live`](crate::TakeMode::Live)): the picture the
    /// producer has now goes out, not the one before — and the first
    /// sixteen frames, which a live take watches to place its grid rather
    /// than sends. Zero for a queued take. Like `slots_skipped`, the
    /// producer's timing against the slots, not a fault of this session.
    pub frames_superseded: u64,
    pub packets_queued: u64,
    pub packets_dropped_no_buffer: u64,
    pub packets_dropped_queue_full: u64,
    /// **Bits on the wire**, in bytes: coded payload only, headers
    /// excluded. Divide by the run's seconds for the Mbps figure C-01's
    /// table is in.
    pub coded_bytes: u64,
    /// Coded units the encoder produced.
    pub coded_units: u64,
    /// Coded units that did not fit one packet and were split — C-01's
    /// 1592-byte finding, counted rather than assumed away. A nonzero
    /// value here is the block-continuation path being exercised in
    /// production, which is exactly what ADR 0026 decision 2 expected.
    pub units_split: u64,
    /// The largest coded unit this session has seen. The number to compare
    /// against the path's MTU when a stream misbehaves.
    pub worst_unit_bytes: u64,
    /// Payloads that could not be built. A bug, not an input problem.
    pub packetize_errors: u64,
    /// Whether the planar frame handed to the codec is platform surfaces
    /// rather than host planes.
    ///
    /// ADR 0025's addendum made the coded path allocate per-plane
    /// surfaces so a plugin takes the frame with no upload of its own —
    /// C-04 measured 1.77 ms against 3.25 for that difference. Whether it
    /// actually engaged is a property of the machine (the system can
    /// refuse a surface allocation), so it is reported rather than
    /// assumed: "no staging copy" is a claim worth being able to check.
    pub stage_is_surface: bool,
    /// **Unpack milliseconds**: mean and worst, for the ruling-8 pass that
    /// turns a packed pgroup frame into planar samples.
    ///
    /// Reported **beside** [`encode`](Self::encode) and never folded into
    /// it, which is a deliberate accounting choice: this is the engine's
    /// own pixel format being paid for, not the codec's work, and an
    /// operator comparing two codecs on the same path must be able to see
    /// which number is whose. It is also the number that goes to zero
    /// when a producer hands over planar pixels already (MV-02), so
    /// keeping it separate is what will make that improvement visible.
    pub unpack: DurationSnapshot,
    /// **Encode milliseconds**: mean and worst.
    pub encode: DurationSnapshot,
    /// What the TX thread did with the packets this session queued: how
    /// many it handed to the kernel, how many left later than the pacing
    /// allows, and how many the kernel had no room for (OBS-10).
    ///
    /// The uncompressed sender has carried these since M4-02 and they are
    /// its honesty counters (ADR 0008/0009); a compressed flow is paced by
    /// the same pacer and owes the same answers. Refreshed once per frame
    /// sent and finally at teardown, so the last snapshot is the whole run.
    pub tx: TxStatsSnapshot,
}

impl CodedSenderStatsSnapshot {
    /// Mean coded bits per frame sent, or zero before the first frame.
    pub fn bits_per_frame(&self) -> u64 {
        (self.coded_bytes * 8)
            .checked_div(self.frames_sent)
            .unwrap_or(0)
    }

    /// Mean packets per frame sent — the number the ST 2110-21 grid is
    /// built from, after the fact.
    pub fn packets_per_frame(&self) -> u64 {
        self.packets_queued
            .checked_div(self.frames_sent)
            .unwrap_or(0)
    }

    /// Whether anything happened that a stream's health depends on.
    /// Lifecycle artifacts, `slots_skipped`, `slots_deferred` and
    /// `frames_superseded` are excluded, per frame-model.md's ratified
    /// reading.
    pub fn has_unexplained_drops(&self) -> bool {
        self.frames_dropped_encode > 0
            || self.frames_dropped_queue_full > 0
            || self.packets_dropped_no_buffer > 0
            || self.packets_dropped_queue_full > 0
            || self.packetize_errors > 0
    }
}

/// A compressed receiver's counters.
#[derive(Debug, Default)]
pub struct CodedSessionStats {
    frames_delivered: AtomicU64,
    frames_damaged: AtomicU64,
    frames_damaged_at_teardown: AtomicU64,
    frames_dropped_no_buffer: AtomicU64,
    frames_dropped_consumer: AtomicU64,
    frames_dropped_decode: AtomicU64,
    frames_dropped_decoder_behind: AtomicU64,
    frames_dropped_partial_start: AtomicU64,
    frames_skipped_rate: AtomicU64,
    packets_skipped_rate: AtomicU64,
    /// Keep one frame in this many (MV-20); the -20 session's knob.
    frame_stride: AtomicU32,
    packets_placed: AtomicU64,
    packets_lost: AtomicU64,
    packets_lost_at_join: AtomicU64,
    packets_ignored_flow: AtomicU64,
    packets_wrong_payload_type: AtomicU64,
    parse_errors_rtp: AtomicU64,
    parse_errors_payload: AtomicU64,
    units_decoded: AtomicU64,
    units_lost: AtomicU64,
    units_lost_at_join: AtomicU64,
    units_lost_at_teardown: AtomicU64,
    units_refused: AtomicU64,
    coded_bytes: AtomicU64,
    sequence_resyncs: AtomicU64,
    /// The packet source's own counters, mirrored the same way the -20
    /// and -30 sessions mirror theirs (C-08). One packet-source contract,
    /// one mirror of it — `crate::stats::RxMirror` is shared rather than
    /// copied.
    rx: crate::stats::RxMirror,
    decode: Durations,
    decode_wait: Durations,
    pack: Durations,
    receive: Durations,
}

impl CodedSessionStats {
    pub(crate) fn frame_delivered(&self) {
        add(&self.frames_delivered, 1);
    }
    pub(crate) fn frame_damaged(&self) {
        add(&self.frames_damaged, 1);
    }
    pub(crate) fn frame_damaged_at_teardown(&self) {
        add(&self.frames_damaged_at_teardown, 1);
    }
    pub(crate) fn frame_dropped_no_buffer(&self) {
        add(&self.frames_dropped_no_buffer, 1);
    }
    pub(crate) fn frame_dropped_consumer(&self) {
        add(&self.frames_dropped_consumer, 1);
    }
    pub(crate) fn frame_dropped_decode(&self) {
        add(&self.frames_dropped_decode, 1);
    }
    pub(crate) fn frame_dropped_decoder_behind(&self) {
        add(&self.frames_dropped_decoder_behind, 1);
    }
    pub(crate) fn frame_dropped_partial_start(&self) {
        add(&self.frames_dropped_partial_start, 1);
    }
    pub(crate) fn frame_skipped_rate(&self) {
        add(&self.frames_skipped_rate, 1);
    }
    pub(crate) fn packet_skipped_rate(&self) {
        add(&self.packets_skipped_rate, 1);
    }

    /// Keep one frame in `stride` from the next frame on (MV-20), exactly
    /// as [`SessionStats::set_frame_stride`](crate::SessionStats::set_frame_stride)
    /// does for the -20 path. A skipped frame's payloads never reach the
    /// unit assembler or the decoder: PyroWave is intra-only, so the next
    /// kept frame decodes on its own.
    pub fn set_frame_stride(&self, stride: u32) {
        self.frame_stride.store(stride.max(1), Ordering::Relaxed);
    }

    /// One frame kept in this many; 1 is every frame.
    pub fn frame_stride(&self) -> u32 {
        self.frame_stride.load(Ordering::Relaxed).max(1)
    }

    pub(crate) fn packet_placed(&self, coded_len: usize) {
        add(&self.packets_placed, 1);
        add(&self.coded_bytes, coded_len as u64);
    }
    pub(crate) fn packets_lost(&self, n: u64) {
        add(&self.packets_lost, n);
    }
    pub(crate) fn packets_lost_at_join(&self, n: u64) {
        add(&self.packets_lost_at_join, n);
    }
    pub(crate) fn packet_ignored_flow(&self) {
        add(&self.packets_ignored_flow, 1);
    }
    pub(crate) fn packet_wrong_payload_type(&self) {
        add(&self.packets_wrong_payload_type, 1);
    }
    pub(crate) fn parse_error_rtp(&self) {
        add(&self.parse_errors_rtp, 1);
    }
    pub(crate) fn parse_error_payload(&self) {
        add(&self.parse_errors_payload, 1);
    }
    pub(crate) fn unit_decoded(&self) {
        add(&self.units_decoded, 1);
    }
    pub(crate) fn units_lost(&self, n: u64) {
        add(&self.units_lost, n);
    }
    pub(crate) fn units_lost_at_join(&self, n: u64) {
        add(&self.units_lost_at_join, n);
    }
    pub(crate) fn units_lost_at_teardown(&self, n: u64) {
        add(&self.units_lost_at_teardown, n);
    }
    pub(crate) fn unit_refused(&self) {
        add(&self.units_refused, 1);
    }
    pub(crate) fn sequence_resyncs(&self, n: u64) {
        add(&self.sequence_resyncs, n);
    }
    /// Refresh the mirrored packet-source counters.
    pub(crate) fn set_rx(&self, snapshot: RxStatsSnapshot) {
        self.rx.store(snapshot);
    }
    pub(crate) fn packed(&self, ns: u64) {
        self.pack.record(ns);
    }
    pub(crate) fn decoded(&self, ns: u64) {
        self.decode.record(ns);
    }
    pub(crate) fn decode_waited(&self, ns: u64) {
        self.decode_wait.record(ns);
    }
    pub(crate) fn received(&self, ns: u64) {
        self.receive.record(ns);
    }

    /// Every counter, as of now.
    pub fn snapshot(&self) -> CodedSessionStatsSnapshot {
        CodedSessionStatsSnapshot {
            frames_delivered: get(&self.frames_delivered),
            frames_damaged: get(&self.frames_damaged),
            frames_damaged_at_teardown: get(&self.frames_damaged_at_teardown),
            frames_dropped_no_buffer: get(&self.frames_dropped_no_buffer),
            frames_dropped_consumer: get(&self.frames_dropped_consumer),
            frames_dropped_decode: get(&self.frames_dropped_decode),
            frames_dropped_decoder_behind: get(&self.frames_dropped_decoder_behind),
            frames_dropped_partial_start: get(&self.frames_dropped_partial_start),
            frames_skipped_rate: get(&self.frames_skipped_rate),
            packets_skipped_rate: get(&self.packets_skipped_rate),
            frame_stride: self.frame_stride.load(Ordering::Relaxed),
            packets_placed: get(&self.packets_placed),
            packets_lost: get(&self.packets_lost),
            packets_lost_at_join: get(&self.packets_lost_at_join),
            packets_ignored_flow: get(&self.packets_ignored_flow),
            packets_wrong_payload_type: get(&self.packets_wrong_payload_type),
            parse_errors_rtp: get(&self.parse_errors_rtp),
            parse_errors_payload: get(&self.parse_errors_payload),
            units_decoded: get(&self.units_decoded),
            units_lost: get(&self.units_lost),
            units_lost_at_join: get(&self.units_lost_at_join),
            units_lost_at_teardown: get(&self.units_lost_at_teardown),
            units_refused: get(&self.units_refused),
            coded_bytes: get(&self.coded_bytes),
            sequence_resyncs: get(&self.sequence_resyncs),
            rx: self.rx.load(),
            two_senders: self.rx.two_senders(),
            decode: self.decode.snapshot(),
            decode_wait: self.decode_wait.snapshot(),
            pack: self.pack.snapshot(),
            receive: self.receive.snapshot(),
        }
    }
}

/// A compressed receiver's counters at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CodedSessionStatsSnapshot {
    pub frames_delivered: u64,
    /// Frames delivered with something missing — flagged, not withheld
    /// (frame-model.md).
    ///
    /// Excludes the teardown flush (see
    /// [`frames_damaged_at_teardown`](Self::frames_damaged_at_teardown)):
    /// this field is a stream-health signal, and stopping is not damage.
    /// The -20 path draws the line in exactly the same place.
    pub frames_damaged: u64,
    /// The frame in flight when the session was told to stop, flushed and
    /// delivered flagged `Damaged` (frame-model.md policy 7) but counted
    /// here instead of `frames_damaged`: a lifecycle artifact, not
    /// evidence the stream is unhealthy. At most one frame is ever in
    /// flight at teardown, so this is 0 or 1 per session.
    pub frames_damaged_at_teardown: u64,
    pub frames_dropped_no_buffer: u64,
    pub frames_dropped_consumer: u64,
    /// Frames the decoder refused outright. Distinct from a *damaged*
    /// frame: damage is the contracted outcome of loss, and this is the
    /// codec saying it could not produce a picture at all.
    pub frames_dropped_decode: u64,
    /// Frames received whole and never decoded because the decoder was
    /// still busy with earlier ones (LX-10): the hand-off between the
    /// session thread and the decode thread was full, and the oldest frame
    /// waiting in it was dropped so the newest could wait instead.
    ///
    /// The cost of a decoder that falls behind — a GPU busy with other
    /// work, or more streams than it can decode — is paid here, in whole
    /// frames, and never in packets: the thread draining the packet queue
    /// no longer waits on a decoder. Read by
    /// [`has_unexplained_drops`](Self::has_unexplained_drops), because a
    /// frame this machine could not decode in time is this machine's
    /// problem, not a lifecycle artifact.
    pub frames_dropped_decoder_behind: u64,
    /// Frames abandoned because the session started mid-frame and could
    /// not know what it had missed — the raw session's counter, with the
    /// same meaning (TEST-03, ratified on TEST-02's review): while still
    /// joining, a frame whose first payload is not unit 0's start is
    /// dropped, never delivered `Complete` with its leading units left to
    /// the decoder's fill. A lifecycle artifact (frame-model.md policy 6),
    /// so not read by [`has_unexplained_drops`](Self::has_unexplained_drops).
    pub frames_dropped_partial_start: u64,
    /// Frames passed over on purpose for the rate (MV-20) — the -20
    /// session's counter, with the same meaning. Never decoded, never a
    /// drop, and not read by [`has_unexplained_drops`](Self::has_unexplained_drops).
    pub frames_skipped_rate: u64,
    /// Their packets: counted, then discarded before the unit assembler.
    pub packets_skipped_rate: u64,
    /// One frame kept in this many, as last set: 2 is a wall's half rate,
    /// and 0 (never set) and 1 both mean every frame.
    pub frame_stride: u32,
    pub packets_placed: u64,
    /// Packets the sequence numbers prove never arrived.
    ///
    /// Excludes what was missing while the session was still *joining*
    /// (see [`packets_lost_at_join`](Self::packets_lost_at_join)), which
    /// is the same line M4-15 drew on the -20 path and `audio_stats`
    /// draws on the -30 one.
    pub packets_lost: u64,
    /// Packets detected missing while the session was still joining
    /// (M4-15): a lifecycle artifact, never `packets_lost`. The group
    /// join, the tap and the session thread do not go live on one
    /// instant, and a consumer asking "is this stream healthy?" must not
    /// have to subtract that startup cost first. Bounded by
    /// `MAX_JOINING_FRAMES`, so loss that outlasts the join cannot hide
    /// here.
    pub packets_lost_at_join: u64,
    pub packets_ignored_flow: u64,
    pub packets_wrong_payload_type: u64,
    pub parse_errors_rtp: u64,
    /// Payloads that were not readable as ST 2110-22.
    pub parse_errors_payload: u64,
    /// Whole coded units handed to the decoder.
    pub units_decoded: u64,
    /// Coded units abandoned because a packet of theirs was lost. Each
    /// one becomes the decoder's deterministic fill — a defined picture,
    /// never a torn frame.
    ///
    /// **The health signal**, with both lifecycle artifacts excluded — so
    /// a clean run reports zero here and names every abandoned unit in
    /// one of the two fields below. Before C-07 it was the raw total, and
    /// a receiver joining mid-frame could not be told apart from a cable
    /// fault: a clean loopback run reported 15–20 lost units and any
    /// health check built on this number failed on the first frame of
    /// every stream it ever joined.
    pub units_lost: u64,
    /// Coded units abandoned while the session was still joining: loss
    /// in the join transient, not evidence of anything about the stream.
    /// The compressed twin of `packets_lost_at_join`.
    ///
    /// Since TEST-03 the frame a receiver arrives in the middle of is
    /// dropped whole at its start (`frames_dropped_partial_start`), and
    /// none of its units is opened, so arriving mid-frame no longer
    /// lands here. What does is loss in the frames after it that the
    /// same transient still reaches.
    pub units_lost_at_join: u64,
    /// The unit still open when the teardown flush ran — this session
    /// stopping, not the stream misbehaving, exactly as
    /// `frames_damaged_at_teardown` is. Whether there is one at all
    /// depends on where in a unit the stop landed, so this is 0 or 1 per
    /// session.
    pub units_lost_at_teardown: u64,
    /// Coded units the decoder itself refused. Counted apart from
    /// `units_lost`, which is the network's doing, because this one is
    /// the codec's.
    pub units_refused: u64,
    /// Coded bytes received, payload headers excluded.
    pub coded_bytes: u64,
    /// Sequence-space restarts seen — the -20 path's counter of the same
    /// name, unchanged in meaning, plus one kind of resync the -20 path
    /// has no need of: a wall-clock watchdog forcing one because packets
    /// kept arriving with nothing being placed (MV-08), rather than a
    /// jump the sequence numbers alone proved was a restart.
    pub sequence_resyncs: u64,
    /// The packet source's own counters, as of the session thread's last
    /// refresh — the same field, fed the same way, that
    /// `SessionStatsSnapshot::rx` has carried on the -20 path since
    /// M2-02.
    ///
    /// # Why a compressed run needed this (C-06 and C-07 both named it)
    ///
    /// Without it, packets lost *below* the session — in the kernel tap's
    /// buffer (`drops_bpf_kernel`), in an exhausted pool, in a full
    /// queue — were invisible on a compressed run. They were never
    /// hidden: they still show up as `packets_lost`, because the
    /// sequence numbers prove they never arrived. But they were
    /// **unattributed**, so a stream losing packets in this machine read
    /// exactly like one losing them on the wire — and those two have
    /// completely different fixes.
    pub rx: RxStatsSnapshot,
    /// Two senders on this stream's group, `(first, other)` (N-31) — the
    /// same judgment as [`crate::SessionStatsSnapshot::two_senders`].
    pub two_senders: Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)>,
    /// **Decode milliseconds**: mean and worst.
    pub decode: DurationSnapshot,
    /// How long a closed frame waited for the decode thread (LX-10): from
    /// the session thread handing it over to the decoder starting on it.
    /// The latency the hand-off adds — a thread wake-up when the decoder
    /// is idle, and the previous frame's decode when it is not.
    pub decode_wait: DurationSnapshot,
    /// **Pack milliseconds**: the mirror of the sender's unpack — turning
    /// the planar samples a decoder produced back into the -20 wire bytes
    /// every consumer of this engine speaks. Separate from `decode` for
    /// the same reason, and it disappears for the same consumers.
    pub pack: DurationSnapshot,
    /// **First packet → the frame handed to its consumer** (TOOL-08): the
    /// compressed twin of the -20 path's arrival→delivery `latency`, on
    /// the engine's clock, one sample per frame handed over. It holds
    /// `decode_wait`, `decode` and `pack`, and the frame's own time on the
    /// wire before them, so a wall compares a raw tile and a PyroWave one
    /// by the same stage.
    pub receive: DurationSnapshot,
}

impl CodedSessionStatsSnapshot {
    /// Whether anything happened that a stream's health depends on.
    ///
    /// Every field read here excludes its own lifecycle artifact since
    /// C-07, so this needs no subtraction and a caller needs none either:
    /// a session that joined mid-frame and was then stopped reports
    /// `false`, and the units and frames that cost it are named in
    /// `units_lost_at_join`, `units_lost_at_teardown` and
    /// `frames_damaged_at_teardown`.
    ///
    /// `frames_damaged` is read here and **is not** read by
    /// `probe live`'s own gate, and the difference is deliberate rather
    /// than an oversight in one of them: this answers "did anything go
    /// wrong for this stream", where a delivered-flagged frame counts,
    /// and probe answers "should this run's exit code fail", where the
    /// loss that caused the damage has already failed it under its own
    /// name (C-06's ruled semantics).
    pub fn has_unexplained_drops(&self) -> bool {
        self.packets_lost > 0
            || self.frames_damaged > 0
            || self.frames_dropped_no_buffer > 0
            || self.frames_dropped_decode > 0
            || self.frames_dropped_decoder_behind > 0
            || self.parse_errors_rtp > 0
            || self.parse_errors_payload > 0
            || self.units_lost > 0
            || self.units_refused > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_report_mean_and_worst_separately() {
        let d = Durations::default();
        assert_eq!(d.snapshot(), DurationSnapshot::default());
        d.record(1_000_000);
        d.record(3_000_000);
        d.record(2_000_000);
        let snap = d.snapshot();
        assert_eq!(snap.count, 3);
        assert_eq!(snap.mean_ns, 2_000_000);
        assert_eq!(snap.worst_ns, 3_000_000);
        assert!((snap.mean_ms() - 2.0).abs() < 1e-9);
        assert!((snap.worst_ms() - 3.0).abs() < 1e-9);
    }

    #[test]
    fn a_sender_reports_bits_and_packets_per_frame() {
        let stats = CodedSenderStats::default();
        for _ in 0..4 {
            stats.packet_queued(1000);
        }
        stats.frame_sent();
        stats.frame_sent();
        let snap = stats.snapshot();
        assert_eq!(snap.coded_bytes, 4000);
        assert_eq!(snap.bits_per_frame(), 16_000);
        assert_eq!(snap.packets_per_frame(), 2);
        assert!(!snap.has_unexplained_drops());
    }

    /// **The property a cumulative mean cannot show** (C-08), which is
    /// the whole reason this field exists.
    ///
    /// The 45-minute GPU-encode soak of 2026-09-16 could report only a
    /// teardown mean, so a thermal knee at minute 20 would have been
    /// invisible. This is that run in miniature: a fast interval, then a
    /// slow one. The interval figures move by a factor of ten; the
    /// cumulative mean barely stirs, and the cumulative *worst* — once
    /// raised — never comes down at all.
    #[test]
    fn interval_encode_figures_move_where_a_cumulative_mean_cannot() {
        let stats = CodedSenderStats::default();

        // A fast minute: many quick frames.
        for _ in 0..100 {
            stats.encoded(1_000_000);
        }
        let fast = stats.take_interval();
        assert_eq!(fast.encode.count, 100);
        assert_eq!(fast.encode.mean_ns, 1_000_000);
        assert_eq!(fast.encode.worst_ns, 1_000_000);

        // Then the knee: the same count, ten times the cost.
        for _ in 0..100 {
            stats.encoded(10_000_000);
        }
        let slow = stats.take_interval();
        assert_eq!(
            slow.encode.mean_ns, 10_000_000,
            "the interval mean must describe the interval, not the run"
        );
        assert_eq!(slow.encode.count, 100, "and be scoped to its own frames");

        // The cumulative figures, for contrast — this is what a reader of
        // the old teardown panel had to work with.
        let cumulative = stats.snapshot();
        assert_eq!(cumulative.encode.count, 200, "both intervals, still");
        assert_eq!(
            cumulative.encode.mean_ns, 5_500_000,
            "the mean of a doubling and a flat run look far more alike than \
             the intervals that produced them"
        );
        assert!(
            slow.encode.mean_ns > cumulative.encode.mean_ns,
            "the knee is visible in the interval and blunted in the mean"
        );
    }

    /// An interval nothing happened in reports nothing, rather than
    /// repeating the last one — a tick during a gap in the stream must
    /// not look like encoding that did not occur.
    #[test]
    fn an_interval_with_no_frames_is_empty_not_stale() {
        let stats = CodedSenderStats::default();
        stats.encoded(5_000_000);
        assert_eq!(stats.take_interval().encode.count, 1);

        let quiet = stats.take_interval();
        assert_eq!(quiet.encode, DurationSnapshot::default());
        assert_eq!(quiet.encode.mean_ns, 0, "no frames, no mean");

        // And the run's own total is untouched by the reads.
        assert_eq!(stats.snapshot().encode.count, 1);
        assert_eq!(stats.snapshot().encode.worst_ns, 5_000_000);
    }

    /// Taking the interval must not disturb the cumulative account the
    /// teardown panel prints — they are two tallies of the same encodes,
    /// not one tally read two ways.
    #[test]
    fn taking_the_interval_leaves_the_run_total_alone() {
        let stats = CodedSenderStats::default();
        for ns in [2_000_000, 8_000_000, 3_000_000] {
            stats.encoded(ns);
            let _ = stats.take_interval();
        }
        let snap = stats.snapshot();
        assert_eq!(snap.encode.count, 3);
        assert_eq!(snap.encode.total_ns, 13_000_000);
        assert_eq!(
            snap.encode.worst_ns, 8_000_000,
            "the run's worst survives every interval read"
        );
    }

    #[test]
    fn a_split_unit_is_counted_and_the_worst_one_is_remembered() {
        let stats = CodedSenderStats::default();
        stats.coded_unit(900, 1);
        stats.coded_unit(1592, 2);
        stats.coded_unit(1200, 1);
        let snap = stats.snapshot();
        assert_eq!(snap.coded_units, 3);
        assert_eq!(snap.units_split, 1, "only the oversized one was split");
        assert_eq!(snap.worst_unit_bytes, 1592, "C-01's number, observed");
    }

    /// The ratified reading of frame-model.md: lifecycle artifacts and a
    /// late producer are not health signals.
    #[test]
    fn lifecycle_artifacts_are_not_unexplained_drops() {
        let stats = CodedSenderStats::default();
        stats.frames_sent_at_teardown(1);
        stats.frames_dropped_at_teardown(3);
        stats.slots_skipped(10);
        stats.slot_deferred();
        assert!(!stats.snapshot().has_unexplained_drops());

        stats.frame_dropped_encode();
        assert!(stats.snapshot().has_unexplained_drops());
    }

    /// **The compressed twin of `stats.rs`'s mirror test** (C-08), and the
    /// counter that matters most is the last one: `drops_bpf_kernel` is
    /// loss that happened in the kernel tap's buffer before the RX thread
    /// could read it, so it never appears in `rx.drops()` and a snapshot
    /// that dropped it would under-report loss the receiver is
    /// responsible for.
    ///
    /// Before this the compressed path had no `rx` at all: those packets
    /// still showed up as `packets_lost`, so nothing was hidden, but a
    /// stream losing packets *in this machine* read exactly like one
    /// losing them on the wire.
    #[test]
    fn the_packet_sources_counters_survive_the_mirror() {
        let stats = CodedSessionStats::default();
        stats.set_rx(RxStatsSnapshot {
            packets: 10,
            bytes: 1000,
            drops_pool_exhausted: 1,
            drops_queue_full: 2,
            recv_errors: 0,
            truncated: 3,
            rx_time_fallbacks: 7,
            packets_ignored_flow: 11,
            drops_bad_checksum: 4,
            drops_bpf_kernel: 13,
            rejoins: 2,
            ..Default::default()
        });
        let snap = stats.snapshot();
        assert_eq!(snap.rx.packets, 10);
        assert_eq!(snap.rx.drops(), 10);
        assert_eq!(
            snap.rx.drops_bpf_kernel, 13,
            "kernel-tap drops are outside rx.drops() and must survive on their own"
        );
        assert_eq!(snap.rx.rx_time_fallbacks, 7);
    }

    /// A fresh session's mirror is all zeros, so a run that lost nothing
    /// below the session says so rather than carrying whatever the field
    /// was initialised to.
    #[test]
    fn a_fresh_session_mirrors_an_empty_source() {
        let snap = CodedSessionStats::default().snapshot();
        assert_eq!(snap.rx, RxStatsSnapshot::default());
    }

    #[test]
    fn a_receivers_counters_separate_the_networks_loss_from_the_codecs() {
        let stats = CodedSessionStats::default();
        stats.units_lost(2);
        stats.unit_refused();
        let snap = stats.snapshot();
        assert_eq!(snap.units_lost, 2);
        assert_eq!(snap.units_refused, 1);
        assert!(snap.has_unexplained_drops());
    }
}
