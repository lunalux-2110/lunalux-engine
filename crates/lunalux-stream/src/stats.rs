//! Per-session counters, in the counter discipline M2-01 established.
//!
//! packet-model.md rule 3: *every* drop, everywhere, increments a named
//! counter visible to Probe — silent loss is the cardinal sin of this
//! project. These are the session-level names (the network-level ones stay
//! exactly as `RxStatsSnapshot` fixed them, and are carried through in
//! [`SessionStatsSnapshot::rx`] so one snapshot explains a whole receive
//! path). The M2-02 SESSION-NOTES propose them for the same stability
//! treatment.
//!
//! All plain relaxed atomics: a counter bump costs a few nanoseconds on the
//! session thread, and monitoring threads read them with
//! [`SessionStats::snapshot`].

use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use lunalux_net::RxStatsSnapshot;
use st2110_core::reassemble::LossPosition;

use crate::drain::{DrainSnapshot, DrainStats};
use crate::latency::{LatencyHistogram, LatencySnapshot};
use crate::rate::{RateEstimate, RateState};

/// Sentinel for "no value" in the packed rate figures. A real ppb reading
/// is at most a few million; `i64::MIN` cannot be one.
const PPB_UNKNOWN: i64 = i64::MIN;

/// Live session counters, shared between the session thread that writes them
/// and whoever reads them.
#[derive(Debug, Default)]
pub struct SessionStats {
    packets_placed: AtomicU64,
    packets_ignored_flow: AtomicU64,
    packets_wrong_payload_type: AtomicU64,
    packets_duplicate: AtomicU64,
    packets_too_late: AtomicU64,
    packets_dropped_no_frame: AtomicU64,
    packets_reordered: AtomicU64,
    packets_lost: AtomicU64,
    packets_lost_at_join: AtomicU64,
    loss_events: AtomicU64,
    /// `at_ext_seq << 32 | missing`, or 0 for "no loss yet" — packed so a
    /// reader never sees a position from one gap with a size from another.
    last_loss: AtomicU64,
    parse_errors_rtp: AtomicU64,
    parse_errors_srd: AtomicU64,
    placement_errors: AtomicU64,
    frames_completed: AtomicU64,
    frames_damaged: AtomicU64,
    frames_damaged_at_teardown: AtomicU64,
    frames_damaged_at_join: AtomicU64,
    frames_dropped_consumer: AtomicU64,
    frames_dropped_no_buffer: AtomicU64,
    frames_dropped_partial_start: AtomicU64,
    frames_dropped_raster_mismatch: AtomicU64,
    /// `width << 32 | height` of the picture actually arriving, or 0 for
    /// "no mismatch" — packed so a reader never sees one raster's width
    /// with another's height (MV-16).
    raster_mismatch: AtomicU64,
    frames_skipped_rate: AtomicU64,
    packets_skipped_rate: AtomicU64,
    /// Keep one frame in this many (MV-20); 0 and 1 both mean every frame.
    /// Written by whoever owns the window, read by the session thread
    /// once per frame it starts.
    frame_stride: AtomicU32,
    sequence_resyncs: AtomicU64,
    /// Mirror of the packet source's counters, refreshed by the session
    /// thread once per drain cycle (not per packet) so a stats reader can
    /// see the whole path without holding the source.
    rx: RxMirror,
    /// The rate estimator's published figures (ADR 0010 decision 1),
    /// refreshed once per assembled frame.
    rate: RateMirror,
    /// Arrival→delivery latency, one sample per delivered frame.
    latency: LatencyHistogram,
    /// What the session thread's drain loop is doing — the instrument that
    /// makes `rx.drops_queue_full` explicable rather than merely counted.
    drain: DrainStats,
}

macro_rules! counter {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        pub fn $name(&self, by: u64) {
            self.$name.fetch_add(by, Ordering::Relaxed);
        }
    };
}

impl SessionStats {
    counter!(packets_placed, "Count packets placed into a frame buffer.");
    counter!(
        packets_ignored_flow,
        "Count packets that arrived on a flow this session does not serve."
    );
    counter!(
        packets_wrong_payload_type,
        "Count packets whose RTP payload type is not the one the SDP declared."
    );
    counter!(packets_duplicate, "Count packets already seen.");
    counter!(
        packets_too_late,
        "Count packets for a frame that has already been handed off."
    );
    counter!(
        packets_dropped_no_frame,
        "Count packets whose frame had already been abandoned (no buffer, or a mid-frame join)."
    );
    counter!(
        packets_reordered,
        "Count packets that arrived out of order but still in time."
    );
    counter!(packets_lost, "Count packets detected missing.");
    counter!(
        packets_lost_at_join,
        "Count packets detected missing while the session was still joining (M4-15): the group \
         join, the tap and the session do not all go live on the same instant, so the stream can \
         look lossy for a few frames purely from that, not from anything wrong with it."
    );
    counter!(loss_events, "Count distinct gaps detected.");
    counter!(
        parse_errors_rtp,
        "Count datagrams whose RTP header would not parse."
    );
    counter!(
        parse_errors_srd,
        "Count payloads whose 2110-20 SRD headers would not parse."
    );
    counter!(
        placement_errors,
        "Count segments that would not fit the declared geometry."
    );
    counter!(frames_completed, "Count frames assembled whole.");
    counter!(frames_damaged, "Count frames assembled with holes.");
    counter!(
        frames_damaged_at_teardown,
        "Count the one frame in flight, if any, flushed damaged at session end."
    );
    counter!(
        frames_damaged_at_join,
        "Count frames delivered damaged while the session was still joining (M4-15): the same \
         lifecycle cost as frames_dropped_partial_start, extended past the single frame that \
         policy covers to however many frames the join transient actually spans."
    );
    counter!(
        frames_dropped_consumer,
        "Count assembled frames the consumer never saw (queue full or gone)."
    );
    counter!(
        frames_dropped_no_buffer,
        "Count frames abandoned because the frame pool was empty."
    );
    counter!(
        frames_dropped_partial_start,
        "Count frames abandoned because the session joined the stream mid-frame."
    );
    counter!(
        frames_dropped_raster_mismatch,
        "Count frames withheld because the picture they carried was smaller than the raster the \
         SDP declared (MV-16)."
    );
    counter!(
        frames_skipped_rate,
        "Count frames passed over on purpose because the session keeps one frame in \
         `frame_stride` (MV-20): not loss and not a drop."
    );
    counter!(
        packets_skipped_rate,
        "Count packets of a frame skipped for the rate (MV-20), discarded before placement."
    );
    counter!(
        sequence_resyncs,
        "Count sequence-space restarts (sender restart, SSRC reuse)."
    );

    /// Keep one frame in `stride` from the next frame on (MV-20): 2 is a
    /// wall's half rate, 1 (or 0) every frame. The frames in between are
    /// counted and dropped before placement; their loss is still counted.
    pub fn set_frame_stride(&self, stride: u32) {
        self.frame_stride.store(stride.max(1), Ordering::Relaxed);
    }

    /// One frame kept in this many; 1 is every frame.
    pub fn frame_stride(&self) -> u32 {
        self.frame_stride.load(Ordering::Relaxed).max(1)
    }

    /// Say what the stream is actually filling when it is not the raster it
    /// was declared (MV-16), or `None` once it is again.
    pub fn set_raster_mismatch(&self, arriving: Option<(u32, u32)>) {
        let packed = arriving.map_or(0, |(w, h)| (u64::from(w) << 32) | u64::from(h));
        self.raster_mismatch.store(packed, Ordering::Relaxed);
    }

    /// Record where the most recent still-standing gap was.
    pub fn set_last_loss(&self, loss: LossPosition) {
        let packed = ((loss.at_ext_seq as u64) << 32) | loss.missing.max(1) as u64;
        self.last_loss.store(packed, Ordering::Relaxed);
    }

    /// Refresh the mirrored packet-source counters.
    pub fn set_rx(&self, snapshot: RxStatsSnapshot) {
        self.rx.store(snapshot);
    }

    /// Publish what the rate estimator currently believes.
    pub fn set_rate(&self, estimate: RateEstimate) {
        self.rate.store(estimate);
    }

    /// Record one frame's arrival→delivery time, in nanoseconds.
    pub fn record_latency_ns(&self, ns: u64) {
        self.latency.record(ns);
    }

    /// Record one pass of the session thread's drain loop: `busy` spent
    /// working, after `gap` spent not looking at the source, with `queued`
    /// packets waiting when it did.
    pub fn record_drain_pass(&self, gap: Duration, busy: Duration, queued: usize) {
        self.drain.record_pass(gap, busy, queued);
    }

    /// Record how long handing one frame to the delivery queue took.
    pub fn record_frame_handoff(&self, took: Duration) {
        self.drain.record_frame_handoff(took);
    }

    /// What the session thread's drain loop has been doing.
    ///
    /// Deliberately **not** part of [`SessionStatsSnapshot`]. That snapshot
    /// is a function of the stream: replay the same capture through the
    /// same code and every field comes back identical, which is what lets
    /// `oracle_replay` assert whole snapshots against golden values. These
    /// figures are a function of the *machine* — how long this thread went
    /// unscheduled, how long a mutex was held — and folding a wall clock
    /// into a golden vector would end that property for good. Read it
    /// alongside `rx.drops_queue_full`: that says packets were lost between
    /// the RX thread and this one, this says why.
    pub fn drain(&self) -> DrainSnapshot {
        self.drain.snapshot()
    }

    /// A consistent-enough view for reporting. Counters are read one at a
    /// time, so a snapshot taken mid-packet can show a packet counted in one
    /// place and not yet the other; over any reporting interval that is
    /// noise, and no count is ever lost.
    pub fn snapshot(&self) -> SessionStatsSnapshot {
        let packed = self.last_loss.load(Ordering::Relaxed);
        SessionStatsSnapshot {
            packets_placed: self.packets_placed.load(Ordering::Relaxed),
            packets_ignored_flow: self.packets_ignored_flow.load(Ordering::Relaxed),
            packets_wrong_payload_type: self.packets_wrong_payload_type.load(Ordering::Relaxed),
            packets_duplicate: self.packets_duplicate.load(Ordering::Relaxed),
            packets_too_late: self.packets_too_late.load(Ordering::Relaxed),
            packets_dropped_no_frame: self.packets_dropped_no_frame.load(Ordering::Relaxed),
            packets_reordered: self.packets_reordered.load(Ordering::Relaxed),
            packets_lost: self.packets_lost.load(Ordering::Relaxed),
            packets_lost_at_join: self.packets_lost_at_join.load(Ordering::Relaxed),
            loss_events: self.loss_events.load(Ordering::Relaxed),
            last_loss: (packed != 0).then_some(LossPosition {
                at_ext_seq: (packed >> 32) as u32,
                missing: packed as u32,
            }),
            parse_errors_rtp: self.parse_errors_rtp.load(Ordering::Relaxed),
            parse_errors_srd: self.parse_errors_srd.load(Ordering::Relaxed),
            placement_errors: self.placement_errors.load(Ordering::Relaxed),
            frames_completed: self.frames_completed.load(Ordering::Relaxed),
            frames_damaged: self.frames_damaged.load(Ordering::Relaxed),
            frames_damaged_at_teardown: self.frames_damaged_at_teardown.load(Ordering::Relaxed),
            frames_damaged_at_join: self.frames_damaged_at_join.load(Ordering::Relaxed),
            frames_dropped_consumer: self.frames_dropped_consumer.load(Ordering::Relaxed),
            frames_dropped_no_buffer: self.frames_dropped_no_buffer.load(Ordering::Relaxed),
            frames_dropped_partial_start: self.frames_dropped_partial_start.load(Ordering::Relaxed),
            frames_dropped_raster_mismatch: self
                .frames_dropped_raster_mismatch
                .load(Ordering::Relaxed),
            raster_mismatch: match self.raster_mismatch.load(Ordering::Relaxed) {
                0 => None,
                packed => Some(((packed >> 32) as u32, packed as u32)),
            },
            frames_skipped_rate: self.frames_skipped_rate.load(Ordering::Relaxed),
            packets_skipped_rate: self.packets_skipped_rate.load(Ordering::Relaxed),
            frame_stride: self.frame_stride.load(Ordering::Relaxed),
            sequence_resyncs: self.sequence_resyncs.load(Ordering::Relaxed),
            rx: self.rx.load(),
            two_senders: self.rx.two_senders(),
            rate: self.rate.load(),
            latency: self.latency.snapshot(),
        }
    }
}

/// A read of [`SessionStats`] at one moment.
///
/// Field names are API: Probe and CI golden files key off them, exactly as
/// they do for `RxStatsSnapshot`. Renaming one is a breaking change that
/// updates its consumers in the same commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStatsSnapshot {
    /// Packets whose pixel data was placed into a frame.
    pub packets_placed: u64,
    /// Packets for another flow on a shared packet source: not loss.
    pub packets_ignored_flow: u64,
    /// Packets whose RTP payload type is not this session's.
    pub packets_wrong_payload_type: u64,
    /// Packets whose sequence number had already been seen.
    pub packets_duplicate: u64,
    /// Packets that arrived after their frame was handed off. Real loss from
    /// the frame's point of view, and evidence of reordering beyond what the
    /// reassembler will wait for.
    pub packets_too_late: u64,
    /// Packets belonging to a frame that had already been abandoned, because
    /// no frame buffer was free or the session joined the stream mid-frame.
    pub packets_dropped_no_frame: u64,
    /// Packets that arrived out of order but in time to be placed. Not loss;
    /// a network-health signal.
    pub packets_reordered: u64,
    /// Packets detected missing from frames (summed sequence gaps).
    pub packets_lost: u64,
    /// Packets detected missing while the session was still joining
    /// (M4-15): a lifecycle artifact, symmetric with
    /// `frames_dropped_partial_start`, and excluded from `packets_lost` for
    /// the same reason — the group join, the tap and the session becoming
    /// live are not one instant, and a consumer asking "is this stream
    /// healthy?" must not have to subtract that startup cost first. Bounded:
    /// packets missing once the session has finished joining are always
    /// `packets_lost`, however long that takes.
    pub packets_lost_at_join: u64,
    /// Distinct gaps behind `packets_lost` (and `packets_lost_at_join`).
    pub loss_events: u64,
    /// Where the most recent still-standing gap was, if any.
    pub last_loss: Option<LossPosition>,
    /// Datagrams that were not parseable RTP.
    pub parse_errors_rtp: u64,
    /// RTP payloads that were not parseable ST 2110-20 SRD payloads.
    pub parse_errors_srd: u64,
    /// Segments that did not fit the declared geometry — a sender/SDP
    /// mismatch, not packet loss.
    pub placement_errors: u64,
    /// Frames assembled whole (delivered, or dropped by the queue).
    pub frames_completed: u64,
    /// Frames assembled with holes, delivered flagged per frame-model.md.
    /// Excludes the teardown flush (see `frames_damaged_at_teardown`): this
    /// field is a stream-health signal, and stopping is not damage.
    pub frames_damaged: u64,
    /// The frame in flight when the session tore down or the source ran dry,
    /// flushed and delivered flagged `Damaged` (frame-model.md policy 7) but
    /// counted here instead of `frames_damaged`: a lifecycle artifact, not
    /// evidence the stream is unhealthy, symmetric with
    /// `frames_dropped_partial_start` for the mid-stream-join case (policy
    /// 6). At most one frame is ever in flight at teardown, so this is 0 or
    /// 1 per session.
    pub frames_damaged_at_teardown: u64,
    /// Frames delivered damaged while the session was still joining
    /// (M4-15): the same lifecycle-artifact treatment as
    /// `frames_damaged_at_teardown`, for the other end of a session's life.
    /// Policy 6 already exempts the one frame in flight when a session
    /// starts (`frames_dropped_partial_start`); this covers the frames
    /// after it that the same join transient can still reach before the
    /// stream stabilises, bounded so ongoing real damage cannot hide here
    /// indefinitely.
    pub frames_damaged_at_join: u64,
    /// Assembled frames the consumer never saw: the queue was full
    /// (newest-wins) or the consumer had gone.
    pub frames_dropped_consumer: u64,
    /// Frames abandoned mid-assembly because no frame buffer was free.
    pub frames_dropped_no_buffer: u64,
    /// Frames abandoned because the session started mid-frame and could not
    /// know what it had missed.
    pub frames_dropped_partial_start: u64,
    /// Frames withheld because the picture they carried was smaller than
    /// the declared raster (MV-16): every packet arrived, and together they
    /// filled only a corner of it. A sender that changed format with no new
    /// SDP — a route that needs redoing, not loss. Showing one would be a
    /// stale inset, so none is shown.
    pub frames_dropped_raster_mismatch: u64,
    /// The picture the stream is actually sending, `(width, height)`, once
    /// it has been short of the declared raster the same way for
    /// [`RASTER_MISMATCH_AFTER`](crate::RASTER_MISMATCH_AFTER) whole frames
    /// in a row. `None` while the stream fills its raster, and again as
    /// soon as a whole frame does.
    pub raster_mismatch: Option<(u32, u32)>,
    /// Two senders on this stream's group and port, `(first, other)`, when
    /// both have been heard within the last second (N-31) — their packets
    /// interleave into one stream, which is why it glitches. Seen only
    /// where the receive path reads the IP header (the BPF tap).
    pub two_senders: Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)>,
    /// Frames passed over on purpose because the session keeps one frame
    /// in [`frame_stride`](Self::frame_stride) (MV-20, a wall's half rate).
    /// Not loss and not part of [`frames_dropped`](Self::frames_dropped):
    /// nothing went wrong with them. Their packets' loss is still counted.
    pub frames_skipped_rate: u64,
    /// The packets of those frames, counted and discarded before placement.
    pub packets_skipped_rate: u64,
    /// One frame kept in this many, as last set: 2 is a wall's half rate.
    /// 0 (never set, so a fresh session's snapshot is still the default
    /// one) and 1 both mean every frame.
    pub frame_stride: u32,
    /// Sequence-space restarts seen (sender restart, SSRC reuse).
    pub sequence_resyncs: u64,
    /// The packet source's own counters, as of the session thread's last
    /// refresh.
    pub rx: RxStatsSnapshot,
    /// What the sender's rate and clock are measured to be doing, per
    /// ADR 0010 decision 1. Never assumed from the SDP: `media_ppb` is
    /// precisely the measurement of how far the SDP is from the truth.
    pub rate: RateEstimate,
    /// Arrival→delivery latency percentiles for this session.
    pub latency: LatencySnapshot,
}

impl SessionStatsSnapshot {
    /// Frames the session assembled: complete, damaged, the one damaged by
    /// teardown if any, and any damaged while still joining — all of them
    /// were delivered to the consumer.
    pub fn frames_assembled(&self) -> u64 {
        self.frames_completed
            + self.frames_damaged
            + self.frames_damaged_at_teardown
            + self.frames_damaged_at_join
    }

    /// Frames that never reached the consumer, for any reason.
    pub fn frames_dropped(&self) -> u64 {
        self.frames_dropped_consumer
            + self.frames_dropped_no_buffer
            + self.frames_dropped_partial_start
            + self.frames_dropped_raster_mismatch
    }

    /// Packets this session took off the source and did not place.
    pub fn packets_discarded(&self) -> u64 {
        self.packets_ignored_flow
            + self.packets_wrong_payload_type
            + self.packets_duplicate
            + self.packets_too_late
            + self.packets_dropped_no_frame
            + self.packets_skipped_rate
            + self.parse_errors_rtp
            + self.parse_errors_srd
    }
}

/// Mirrors `RxStatsSnapshot` in atomics so the session thread can publish it
/// for readers that do not own the packet source.
///
/// `pub(crate)` because the audio session mirrors the same source counters
/// the same way (M5-01a) — there is one packet source contract, so there is
/// one mirror of it.
#[derive(Debug, Default)]
pub(crate) struct RxMirror {
    packets: AtomicU64,
    bytes: AtomicU64,
    drops_pool_exhausted: AtomicU64,
    drops_queue_full: AtomicU64,
    recv_errors: AtomicU64,
    truncated: AtomicU64,
    rx_time_fallbacks: AtomicU64,
    packets_ignored_flow: AtomicU64,
    drops_bad_checksum: AtomicU64,
    drops_bpf_kernel: AtomicU64,
    rejoins: AtomicU64,
    source_a: AtomicU32,
    from_a: AtomicU64,
    source_b: AtomicU32,
    from_b: AtomicU64,
    /// When `from_a` and `from_b` last moved, in milliseconds on
    /// [`mirror_clock`] (N-31): two senders is both within
    /// [`TWO_SENDERS_WITHIN`].
    a_moved_ms: AtomicU64,
    b_moved_ms: AtomicU64,
}

/// How recently both senders on one group must have been heard for the
/// stream to be said to have two (N-31). A second's worth: long enough
/// that a mirror refreshed once per drain always sees both, short enough
/// that a sender switched off stops being named at once.
pub const TWO_SENDERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// Milliseconds since this process first asked, plus one so that zero
/// stays "never".
fn mirror_clock() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(std::time::Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX) + 1
}

impl RxMirror {
    /// Two senders on this stream's group, `(first, other)`, when packets
    /// from both have arrived within [`TWO_SENDERS_WITHIN`] (N-31).
    pub(crate) fn two_senders(&self) -> Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
        let now = mirror_clock();
        let within = u64::try_from(TWO_SENDERS_WITHIN.as_millis()).unwrap_or(u64::MAX);
        let recent = |at: &AtomicU64| {
            let at = at.load(Ordering::Relaxed);
            at != 0 && now.saturating_sub(at) <= within
        };
        if !(recent(&self.a_moved_ms) && recent(&self.b_moved_ms)) {
            return None;
        }
        let address = |raw: &AtomicU32| match raw.load(Ordering::Relaxed) {
            0 => None,
            raw => Some(std::net::Ipv4Addr::from(raw)),
        };
        Some((address(&self.source_a)?, address(&self.source_b)?))
    }

    pub(crate) fn store(&self, s: RxStatsSnapshot) {
        let now = mirror_clock();
        if self.from_a.swap(s.from_a, Ordering::Relaxed) != s.from_a {
            self.a_moved_ms.store(now, Ordering::Relaxed);
        }
        if self.from_b.swap(s.from_b, Ordering::Relaxed) != s.from_b {
            self.b_moved_ms.store(now, Ordering::Relaxed);
        }
        let raw = |address: Option<std::net::Ipv4Addr>| address.map_or(0, u32::from);
        self.source_a.store(raw(s.source_a), Ordering::Relaxed);
        self.source_b.store(raw(s.source_b), Ordering::Relaxed);
        self.packets.store(s.packets, Ordering::Relaxed);
        self.bytes.store(s.bytes, Ordering::Relaxed);
        self.drops_pool_exhausted
            .store(s.drops_pool_exhausted, Ordering::Relaxed);
        self.drops_queue_full
            .store(s.drops_queue_full, Ordering::Relaxed);
        self.recv_errors.store(s.recv_errors, Ordering::Relaxed);
        self.truncated.store(s.truncated, Ordering::Relaxed);
        self.rx_time_fallbacks
            .store(s.rx_time_fallbacks, Ordering::Relaxed);
        self.packets_ignored_flow
            .store(s.packets_ignored_flow, Ordering::Relaxed);
        self.drops_bad_checksum
            .store(s.drops_bad_checksum, Ordering::Relaxed);
        self.drops_bpf_kernel
            .store(s.drops_bpf_kernel, Ordering::Relaxed);
        self.rejoins.store(s.rejoins, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> RxStatsSnapshot {
        RxStatsSnapshot {
            packets: self.packets.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            drops_pool_exhausted: self.drops_pool_exhausted.load(Ordering::Relaxed),
            drops_queue_full: self.drops_queue_full.load(Ordering::Relaxed),
            recv_errors: self.recv_errors.load(Ordering::Relaxed),
            truncated: self.truncated.load(Ordering::Relaxed),
            rx_time_fallbacks: self.rx_time_fallbacks.load(Ordering::Relaxed),
            packets_ignored_flow: self.packets_ignored_flow.load(Ordering::Relaxed),
            drops_bad_checksum: self.drops_bad_checksum.load(Ordering::Relaxed),
            drops_bpf_kernel: self.drops_bpf_kernel.load(Ordering::Relaxed),
            rejoins: self.rejoins.load(Ordering::Relaxed),
            source_a: match self.source_a.load(Ordering::Relaxed) {
                0 => None,
                raw => Some(std::net::Ipv4Addr::from(raw)),
            },
            from_a: self.from_a.load(Ordering::Relaxed),
            source_b: match self.source_b.load(Ordering::Relaxed) {
                0 => None,
                raw => Some(std::net::Ipv4Addr::from(raw)),
            },
            from_b: self.from_b.load(Ordering::Relaxed),
        }
    }
}

/// Mirrors [`RateEstimate`] in atomics so a monitoring thread can read
/// the estimator's answer without touching the estimator, which belongs
/// to the session thread.
///
/// The optional figures use sentinels rather than a separate validity
/// flag: a reader can never see a "valid" bit that belongs to a different
/// write than the value beside it. That is also why `Default` is written
/// out rather than derived — a mirror nothing has written yet must read as
/// "nothing known", and a derived default would read as "exactly zero
/// ppb", which is a confident claim about a stream not one frame of which
/// has been seen.
#[derive(Debug)]
struct RateMirror {
    /// 0 = settling, 1 = locked.
    locked: AtomicU64,
    /// 0 = no estimate.
    source_period_ns: AtomicU64,
    media_ppb: AtomicI64,
    drift_ppb: AtomicI64,
    baseline_frames: AtomicU64,
    resets: AtomicU64,
}

impl RateMirror {
    fn store(&self, estimate: RateEstimate) {
        self.locked.store(
            u64::from(estimate.state == RateState::Locked),
            Ordering::Relaxed,
        );
        self.source_period_ns
            .store(estimate.source_period_ns.unwrap_or(0), Ordering::Relaxed);
        self.media_ppb
            .store(estimate.media_ppb.unwrap_or(PPB_UNKNOWN), Ordering::Relaxed);
        self.drift_ppb
            .store(estimate.drift_ppb.unwrap_or(PPB_UNKNOWN), Ordering::Relaxed);
        self.baseline_frames
            .store(estimate.baseline_frames, Ordering::Relaxed);
        self.resets.store(estimate.resets, Ordering::Relaxed);
    }

    fn load(&self) -> RateEstimate {
        let ppb = |value: i64| (value != PPB_UNKNOWN).then_some(value);
        let period = self.source_period_ns.load(Ordering::Relaxed);
        RateEstimate {
            state: if self.locked.load(Ordering::Relaxed) == 1 {
                RateState::Locked
            } else {
                RateState::Settling
            },
            source_period_ns: (period != 0).then_some(period),
            media_ppb: ppb(self.media_ppb.load(Ordering::Relaxed)),
            drift_ppb: ppb(self.drift_ppb.load(Ordering::Relaxed)),
            baseline_frames: self.baseline_frames.load(Ordering::Relaxed),
            resets: self.resets.load(Ordering::Relaxed),
        }
    }
}

impl Default for RateMirror {
    fn default() -> Self {
        Self {
            locked: AtomicU64::new(0),
            source_period_ns: AtomicU64::new(0),
            media_ppb: AtomicI64::new(PPB_UNKNOWN),
            drift_ppb: AtomicI64::new(PPB_UNKNOWN),
            baseline_frames: AtomicU64::new(0),
            resets: AtomicU64::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_start_at_zero_and_only_go_up() {
        let stats = SessionStats::default();
        assert_eq!(stats.snapshot(), SessionStatsSnapshot::default());

        stats.packets_placed(3);
        stats.frames_completed(1);
        stats.frames_damaged(2);
        stats.frames_damaged_at_teardown(1);
        stats.frames_dropped_consumer(1);
        let snap = stats.snapshot();
        assert_eq!(snap.packets_placed, 3);
        assert_eq!(snap.frames_assembled(), 4);
        assert_eq!(snap.frames_dropped(), 1);
    }

    #[test]
    fn last_loss_round_trips_through_its_packed_word() {
        let stats = SessionStats::default();
        assert_eq!(stats.snapshot().last_loss, None);
        stats.set_last_loss(LossPosition {
            at_ext_seq: 0xDEAD_BEEF,
            missing: 17,
        });
        assert_eq!(
            stats.snapshot().last_loss,
            Some(LossPosition {
                at_ext_seq: 0xDEAD_BEEF,
                missing: 17
            })
        );
    }

    /// A gap recorded at sequence 0 with size 0 would pack to the same word
    /// as "no loss"; sizes are floored at 1 so it cannot happen.
    #[test]
    fn a_gap_at_sequence_zero_is_still_reported() {
        let stats = SessionStats::default();
        stats.set_last_loss(LossPosition {
            at_ext_seq: 0,
            missing: 0,
        });
        assert_eq!(
            stats.snapshot().last_loss,
            Some(LossPosition {
                at_ext_seq: 0,
                missing: 1
            })
        );
    }

    #[test]
    fn rx_counters_are_mirrored_for_readers_without_the_source() {
        let stats = SessionStats::default();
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
        // Post-M2-04, `truncated` counts as a drop (MSG_TRUNC = datagram
        // lost); post-M2-09 so does a datagram whose UDP checksum failed.
        assert_eq!(snap.rx.drops(), 10);
        assert_eq!(snap.rx.truncated, 3);
        assert_eq!(snap.rx.rx_time_fallbacks, 7);
        // The BPF path's own counters have to survive the mirror too, or a
        // session snapshot would under-report loss that happened in the
        // kernel's tap buffer.
        assert_eq!(snap.rx.packets_ignored_flow, 11);
        assert_eq!(snap.rx.drops_bad_checksum, 4);
        assert_eq!(snap.rx.drops_bpf_kernel, 13);
        assert_eq!(snap.rx.rejoins, 2, "R-50: a join that was made again");
    }

    #[test]
    fn discard_helper_sums_every_reason_a_packet_is_not_placed() {
        let stats = SessionStats::default();
        stats.packets_ignored_flow(1);
        stats.packets_wrong_payload_type(2);
        stats.packets_duplicate(3);
        stats.packets_too_late(4);
        stats.packets_dropped_no_frame(5);
        stats.parse_errors_rtp(6);
        stats.parse_errors_srd(7);
        assert_eq!(stats.snapshot().packets_discarded(), 28);
    }

    /// N-31: two senders is both addresses' counts moving within a second;
    /// one sender, or a stranger long gone, is not.
    #[test]
    fn two_senders_is_both_moving_within_a_second() {
        let mirror = RxMirror::default();
        let (a, b) = (
            std::net::Ipv4Addr::new(10, 0, 0, 100),
            std::net::Ipv4Addr::new(10, 0, 0, 99),
        );
        let seen = |from_a, from_b| RxStatsSnapshot {
            source_a: Some(a),
            from_a,
            source_b: (from_b > 0).then_some(b),
            from_b,
            ..Default::default()
        };
        mirror.store(seen(10, 0));
        mirror.store(seen(20, 0));
        assert_eq!(mirror.two_senders(), None, "one sender");
        mirror.store(seen(30, 5));
        assert_eq!(mirror.two_senders(), Some((a, b)));
        assert_eq!(mirror.load().from_b, 5);
    }
}
