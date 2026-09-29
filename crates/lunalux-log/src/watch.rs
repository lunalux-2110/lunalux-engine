//! Counters that moved, turned into events that say *when*.
//!
//! Task brief: S-01. The owner watched occasional glitches on two decoded
//! outputs, every counter we could read said clean, and afterwards there
//! was nothing to analyse — no timestamps, no correlation, no way to tell
//! our own late wave from a box hiccup from the display chain. A tick once
//! a second cannot answer that: by the time the next tick lands, "when"
//! has already been rounded away.
//!
//! So a tool hands its snapshot to a watch on every pass of the loop it
//! already has — 20 ms in `probe live`, a render pass in the viewer, a
//! frame in `pattern` — and the watch emits an [`crate::Event`] the moment
//! a counter it cares about moves. Ticks stay at one a second; the events
//! land between them, stamped to the millisecond.
//!
//! ## Where this may run
//!
//! **Not on a media thread.** Events own `String`s and a `Vec`, so
//! emitting one allocates, and the hot-path rules (`conventions.md`) rule
//! that out on the RX, TX, packetize and reassembly paths. Every caller
//! here is a *tool's* loop — Probe's poll loop, the viewer's render
//! thread, `pattern`'s frame loop — which are control-plane threads that
//! already build `String`s for the screen. [`ReceiverWatch::observe`] and
//! [`SenderWatch::observe`] allocate **nothing** on a pass where nothing
//! glitched, which is the pass that happens millions of times; that is
//! held by `tests/no_alloc_logging.rs`.
//!
//! Call sites gate on [`crate::is_on`] first, as everything in this crate
//! does, so with logging off a watch is never even reached:
//!
//! ```no_run
//! # use lunalux_log::ReceiverWatch;
//! # use std::time::Instant;
//! # let (mut watch, receiver) = (ReceiverWatch::new("SDI 1"), ());
//! # fn stats(_: &()) -> lunalux_stream::SessionStatsSnapshot { Default::default() }
//! if lunalux_log::is_on() {
//!     watch.observe(&stats(&receiver), Instant::now());
//! }
//! ```
//!
//! ## Why a glitchy link does not become a firehose
//!
//! A link losing half its packets would otherwise put thousands of lines a
//! second in the file, overrun the log queue, and take the ticks down with
//! it — the run would be *less* diagnosable, not more. Two rules stop
//! that, and neither of them loses the first event, which is the one that
//! says when it started:
//!
//! - **Packet loss is never its own event.** It is reported *on* the
//!   damaged frame it damaged, which is bounded by the frame rate.
//! - **One event per kind per stream per [`COALESCE`] second.** The first
//!   occurrence after a quiet second is emitted immediately, with its own
//!   detail; anything inside the second after it is counted and folded
//!   into one event at the end of it. So an isolated glitch is one line at
//!   the moment it happened, and a stream that is glitching continuously
//!   is one line a second saying how badly.

use std::time::{Duration, Instant};

use lunalux_stream::{SenderStatsSnapshot, SessionStatsSnapshot};

use crate::name::Name;

/// How often one kind of glitch may put a line in the file, per stream.
///
/// The first occurrence after a quiet window is always immediate — this
/// bounds the *repeat* rate, not the latency of the first report.
pub const COALESCE: Duration = Duration::from_secs(1);

/// How long a session must see no packets at all before the watch calls
/// the stream lost.
///
/// Two seconds, like the receiver report's (N-13): this is a verdict about
/// the *session* — have packets stopped — and one late burst must not read
/// as a stream that stopped. It is not the screen's rule. Since MV-23 a
/// viewer's picture goes black a tenth of a second after its last frame
/// (`lunalux_view::viewstats::no_picture_after`), so in one viewer log the
/// `signal` event comes first and this one, if the packets really have
/// stopped, follows — see [`ReceiverWatch`] on why there are two.
pub const SIGNAL_LOST_AFTER: Duration = Duration::from_secs(2);

/// The window a late fraction is measured over.
///
/// The brief's threshold is phrased per second; the window is shorter so
/// that a wave's *duration* and *peak* mean something finer than the tick
/// they were invisible in. Four of these make the second.
pub const LATE_WAVE_WINDOW: Duration = Duration::from_millis(250);

/// The share of a window's packets that must leave late for the window to
/// count as late — the brief's "say, 5%".
pub const LATE_WAVE_FRACTION: f64 = 0.05;

/// How many consecutive windows under [`LATE_WAVE_FRACTION`] end a wave.
/// Four of them is one whole second clean, so a wave that flickers either
/// side of the threshold is reported as one wave and not as five.
pub const LATE_WAVE_QUIET_WINDOWS: u32 = 4;

/// The counters a receiver watch keys off, read out of the snapshot once.
///
/// Deliberately the *health* counters and not the lifecycle ones:
/// `frames_damaged_at_join` and `frames_damaged_at_teardown` are a
/// session's cost of starting and stopping (M4-15, M2-05), and an event
/// for each would put two glitches in every clean run's file.
#[derive(Clone, Copy, Default)]
struct Counters {
    packets_placed: u64,
    packets_lost: u64,
    loss_events: u64,
    frames_completed: u64,
    frames_damaged: u64,
    frames_dropped_consumer: u64,
    frames_dropped_no_buffer: u64,
    sequence_resyncs: u64,
}

impl Counters {
    fn of(s: &SessionStatsSnapshot) -> Counters {
        Counters {
            packets_placed: s.packets_placed,
            packets_lost: s.packets_lost,
            loss_events: s.loss_events,
            frames_completed: s.frames_completed,
            frames_damaged: s.frames_damaged,
            frames_dropped_consumer: s.frames_dropped_consumer,
            frames_dropped_no_buffer: s.frames_dropped_no_buffer,
            sequence_resyncs: s.sequence_resyncs,
        }
    }
}

/// Which glitch a [`Pending`] slot is holding. The array index is the
/// discriminant, so adding one means adding a slot.
#[derive(Clone, Copy)]
enum Kind {
    Damaged = 0,
    Missed = 1,
    Resync = 2,
}

const KINDS: usize = 3;

/// What has happened of one kind since the last event of that kind was
/// written, and when that was.
#[derive(Clone, Copy, Default)]
struct Pending {
    /// Occurrences — damaged frames, missed frames, resyncs — folded in.
    count: u64,
    /// Packets and gaps charged over the same span, for the kinds that
    /// carry loss detail.
    packets_lost: u64,
    loss_events: u64,
    /// The newest gap seen over the span: where it started and how many
    /// packets wide it was.
    at_ext_seq: Option<u32>,
    loss_packets: u32,
    /// When the span being folded began, and when this kind last put a
    /// line in the file.
    since: Option<Instant>,
    last_emit: Option<Instant>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Whether a line may be written now: nothing of this kind yet, or the
    /// coalescing window since the last one has passed.
    fn due(&self, now: Instant) -> bool {
        self.last_emit
            .is_none_or(|last| now.duration_since(last) >= COALESCE)
    }

    fn clear(&mut self, now: Instant) {
        let last_emit = Some(now);
        *self = Pending {
            last_emit,
            ..Pending::default()
        };
    }
}

/// One receiver session's glitches, watched between ticks.
///
/// A tool hands this every pass of the loop it already has — 20 ms in
/// `probe live`, a render pass in the viewer — and it emits an
/// [`crate::Event`] the moment a counter it cares about moves: a damaged
/// frame with the gap that damaged it, a frame the consumer never saw, a
/// sequence resync, a stream that stopped arriving and came back. Ticks
/// stay at one a second; these land between them, stamped to the
/// millisecond.
///
/// **Not for a media thread.** Emitting an event allocates, so every
/// caller is a tool's control-plane loop; see this module's header for the
/// whole cost argument, and for the two rules that stop a link losing half
/// its packets from becoming a firehose.
///
/// A viewer run carries **two** judgements about the signal and that is on
/// purpose: this one says whether the *session* is still completing frames
/// (the packets), and the viewer's own `signal` event says whether frames
/// are still reaching the *screen* (the display chain). When they disagree
/// the file has answered the question S-01 exists for — whether a glitch
/// was the wire or the box.
pub struct ReceiverWatch {
    name: Name,
    /// Which run of the log the baseline belongs to. Logging turned off
    /// and on again is a new file and a new baseline: the counters kept
    /// climbing while nobody was watching, and reporting that gap as one
    /// enormous glitch would be a lie about when it happened.
    ///
    /// The same rule applies to the very first pass, which is why a watch
    /// never reports anything on it: a watch is built when the tool first
    /// looks, and whatever the counters already say happened before that
    /// did not happen *while it was watching*. Nothing is lost — the first
    /// tick's `delta` equals its totals for exactly this reason, so the
    /// file still accounts for the run from its start.
    generation: u64,
    prior: Option<Counters>,
    pending: [Pending; KINDS],
    /// When a packet of this stream was last placed, and whether the
    /// stream is currently being called lost.
    last_packet_at: Option<Instant>,
    signal_lost: bool,
}

impl ReceiverWatch {
    /// A watch for the session called `name` — the SDP session name, or
    /// whatever the tool puts on its own stats lines.
    pub fn new(name: &str) -> ReceiverWatch {
        ReceiverWatch {
            name: Name::new(name),
            generation: 0,
            prior: None,
            pending: [Pending::default(); KINDS],
            last_packet_at: None,
            signal_lost: false,
        }
    }

    /// Reads this pass's snapshot and writes whatever it says happened.
    ///
    /// Cheap enough for the loop a tool already has: on a pass where
    /// nothing moved it is a handful of integer comparisons and no
    /// allocation at all.
    pub fn observe(&mut self, stats: &SessionStatsSnapshot, now: Instant) {
        let counters = Counters::of(stats);
        let generation = crate::generation();
        let Some(prior) = self.prior.filter(|_| self.generation == generation) else {
            self.rebase(counters, generation, now);
            return;
        };
        self.prior = Some(counters);

        let damaged = counters.frames_damaged.saturating_sub(prior.frames_damaged);
        let missed = counters
            .frames_dropped_consumer
            .saturating_sub(prior.frames_dropped_consumer)
            + counters
                .frames_dropped_no_buffer
                .saturating_sub(prior.frames_dropped_no_buffer);
        let resyncs = counters
            .sequence_resyncs
            .saturating_sub(prior.sequence_resyncs);
        let packets_lost = counters.packets_lost.saturating_sub(prior.packets_lost);
        let loss_events = counters.loss_events.saturating_sub(prior.loss_events);

        if damaged > 0 {
            let slot = &mut self.pending[Kind::Damaged as usize];
            slot.fold(now, damaged, packets_lost, loss_events, stats);
        } else if packets_lost > 0 {
            // Loss that damaged no frame still belongs to the next damaged
            // frame's account of the span, so it is folded in rather than
            // announced: a gap the reassembler recovered from is not a
            // glitch anybody saw.
            let slot = &mut self.pending[Kind::Damaged as usize];
            slot.packets_lost += packets_lost;
            slot.loss_events += loss_events;
            slot.note_gap(stats);
        }
        if missed > 0 {
            self.pending[Kind::Missed as usize].fold(now, missed, 0, 0, stats);
        }
        if resyncs > 0 {
            self.pending[Kind::Resync as usize].fold(now, resyncs, 0, 0, stats);
        }

        self.watch_signal(&counters, prior, now);
        self.flush(&counters, now);
    }

    /// Writes anything still folded up, whatever the coalescing window
    /// says, and closes an open signal loss. For the end of a run: a file
    /// that stops mid-glitch should still carry it.
    pub fn finish(&mut self, now: Instant) {
        let Some(counters) = self.prior else {
            return;
        };
        for index in 0..KINDS {
            if !self.pending[index].is_empty() {
                self.emit(index, &counters, now);
            }
        }
    }

    /// Takes the current counters as "nothing has happened yet".
    fn rebase(&mut self, counters: Counters, generation: u64, now: Instant) {
        self.generation = generation;
        self.prior = Some(counters);
        self.pending = [Pending::default(); KINDS];
        self.last_packet_at = (counters.packets_placed > 0).then_some(now);
        self.signal_lost = false;
    }

    /// The stream stopping, and the stream coming back.
    ///
    /// Keyed on **packets placed** and not on frames completed, because
    /// those are two different questions and the file should be able to
    /// answer both: a stream whose every frame is damaged has not stopped
    /// arriving, it is arriving broken, and calling that a lost signal
    /// would send a reader looking at the wrong end of the cable. What
    /// *did* happen to the frames is `frame_damaged` and `frames_missed`,
    /// on the same timeline.
    ///
    /// Only ever after packets have been seen at least once: a session
    /// that has not received anything yet is a run that has not started,
    /// not a signal that was lost, and the viewer's card already says
    /// `never_seen`.
    fn watch_signal(&mut self, counters: &Counters, prior: Counters, now: Instant) {
        if counters.packets_placed > prior.packets_placed {
            if self.signal_lost {
                let quiet_ms = self
                    .last_packet_at
                    .map(|at| now.duration_since(at).as_millis() as u64)
                    .unwrap_or(0);
                self.signal_lost = false;
                crate::event("stream_signal")
                    .about(self.name.as_str())
                    .message(format!(
                        "packets are arriving again after {:.1}s of nothing",
                        quiet_ms as f64 / 1000.0
                    ))
                    .field("state", "returned")
                    .field("quiet_ms", quiet_ms)
                    .field("packets_placed", counters.packets_placed)
                    .field("frames_completed", counters.frames_completed)
                    .emit();
            }
            self.last_packet_at = Some(now);
            return;
        }
        if self.signal_lost {
            return;
        }
        let Some(at) = self.last_packet_at else {
            return;
        };
        let quiet = now.duration_since(at);
        if quiet <= SIGNAL_LOST_AFTER {
            return;
        }
        self.signal_lost = true;
        crate::event("stream_signal")
            .about(self.name.as_str())
            .message(format!(
                "no packet has arrived for {:.1}s — the stream has stopped",
                quiet.as_secs_f64()
            ))
            .field("state", "lost")
            .field("quiet_ms", quiet.as_millis() as u64)
            .field("packets_placed", counters.packets_placed)
            .field("frames_completed", counters.frames_completed)
            .emit();
    }

    /// Writes every kind whose coalescing window has come round.
    fn flush(&mut self, counters: &Counters, now: Instant) {
        for index in 0..KINDS {
            if !self.pending[index].is_empty() && self.pending[index].due(now) {
                self.emit(index, counters, now);
            }
        }
    }

    fn emit(&mut self, index: usize, counters: &Counters, now: Instant) {
        let slot = self.pending[index];
        let span_ms = slot
            .since
            .map(|since| now.duration_since(since).as_millis() as u64)
            .unwrap_or(0);
        let mut event = match index {
            index if index == Kind::Damaged as usize => crate::event("frame_damaged")
                .message(damaged_sentence(slot.count, slot.packets_lost))
                .field("frames", slot.count)
                .field("frames_damaged", counters.frames_damaged)
                .field("frames_completed", counters.frames_completed)
                .field("packets_lost", slot.packets_lost)
                .field("loss_events", slot.loss_events)
                .field("loss_packets", u64::from(slot.loss_packets))
                .field("at_ext_seq", slot.at_ext_seq.map(u64::from))
                .field(
                    "through_ext_seq",
                    slot.at_ext_seq
                        .map(|at| u64::from(at) + u64::from(slot.loss_packets).saturating_sub(1)),
                ),
            index if index == Kind::Missed as usize => crate::event("frames_missed")
                .message(format!(
                    "{} assembled frame(s) never reached the consumer",
                    slot.count
                ))
                .field("frames", slot.count)
                .field("frames_dropped_consumer", counters.frames_dropped_consumer)
                .field(
                    "frames_dropped_no_buffer",
                    counters.frames_dropped_no_buffer,
                )
                .field("frames_completed", counters.frames_completed),
            _ => crate::event("sequence_resync")
                .message(format!(
                    "the sequence space restarted {} time(s) — a sender restart or an SSRC reuse",
                    slot.count
                ))
                .field("resyncs", slot.count)
                .field("sequence_resyncs", counters.sequence_resyncs),
        };
        event = event.about(self.name.as_str()).field("span_ms", span_ms);
        event.emit();
        self.pending[index].clear(now);
    }
}

impl Pending {
    /// Adds this pass's occurrences to the span being folded.
    fn fold(
        &mut self,
        now: Instant,
        count: u64,
        packets_lost: u64,
        loss_events: u64,
        stats: &SessionStatsSnapshot,
    ) {
        if self.is_empty() {
            self.since = Some(now);
        }
        self.count += count;
        self.packets_lost += packets_lost;
        self.loss_events += loss_events;
        self.note_gap(stats);
    }

    /// Keeps the newest still-standing gap the session reported, which is
    /// the one that damaged the frame this pass saw.
    fn note_gap(&mut self, stats: &SessionStatsSnapshot) {
        if let Some(loss) = stats.last_loss {
            self.at_ext_seq = Some(loss.at_ext_seq);
            self.loss_packets = loss.missing;
        }
    }
}

/// The sentence a person reads first, in the file and in a summary.
fn damaged_sentence(frames: u64, packets_lost: u64) -> String {
    format!("{frames} frame(s) delivered with holes — {packets_lost} packet(s) missing")
}

/// The counters a sender watch keys off.
#[derive(Clone, Copy, Default)]
struct SendCounters {
    packets: u64,
    packets_late: u64,
    late_ns_max: u64,
    drops: u64,
    slots_skipped: u64,
}

impl SendCounters {
    fn of(s: &SenderStatsSnapshot) -> SendCounters {
        SendCounters {
            packets: s.tx.packets,
            packets_late: s.tx.packets_late,
            late_ns_max: s.tx.late_ns_max,
            // Every way a packet or a frame can fail to leave, as one
            // number: the event names which of them moved, and the tick on
            // the same second carries all of them separately.
            drops: s.tx.drops_send_blocked
                + s.tx.drops_send_error
                + s.tx.queue_full
                + s.tx.pool_exhausted
                + s.packets_dropped_queue_full
                + s.packets_dropped_no_buffer
                + s.frames_dropped_queue_full
                + s.packetize_errors,
            slots_skipped: s.slots_skipped,
        }
    }
}

/// A stretch of windows over the late threshold, being measured.
#[derive(Clone, Copy)]
struct Wave {
    began: Instant,
    last_above: Instant,
    peak_fraction: f64,
    packets: u64,
    packets_late: u64,
    late_ns_max_before: u64,
    quiet_windows: u32,
}

/// One sender session's glitches, watched between ticks, on the same
/// terms as [`ReceiverWatch`] — a tool's own loop, never a media thread.
///
/// The one the brief names is the **late wave**: the pacer failing to get
/// packets out on their boundary, which a tick reports only as a bigger
/// number next second with no way to tell a two-second storm from a
/// steady drizzle. A wave here has an onset, a peak and a duration.
pub struct SenderWatch {
    name: Name,
    generation: u64,
    /// Updated every pass, for the drop counters.
    prior: Option<SendCounters>,
    /// Updated once per [`LATE_WAVE_WINDOW`], for the late fraction.
    window: Option<(Instant, SendCounters)>,
    wave: Option<Wave>,
    drops: Pending,
}

impl SenderWatch {
    /// A watch for the sender called `name`.
    pub fn new(name: &str) -> SenderWatch {
        SenderWatch {
            name: Name::new(name),
            generation: 0,
            prior: None,
            window: None,
            wave: None,
            drops: Pending::default(),
        }
    }

    /// Reads this pass's snapshot and writes whatever it says happened.
    pub fn observe(&mut self, stats: &SenderStatsSnapshot, now: Instant) {
        let counters = SendCounters::of(stats);
        let generation = crate::generation();
        let Some(prior) = self.prior.filter(|_| self.generation == generation) else {
            self.rebase(counters, generation, now);
            return;
        };
        self.prior = Some(counters);

        let dropped = counters.drops.saturating_sub(prior.drops);
        let skipped = counters.slots_skipped.saturating_sub(prior.slots_skipped);
        if dropped > 0 || skipped > 0 {
            if self.drops.is_empty() {
                self.drops.since = Some(now);
            }
            self.drops.count += dropped + skipped;
            self.drops.packets_lost += dropped;
            self.drops.loss_events += skipped;
        }
        if !self.drops.is_empty() && self.drops.due(now) {
            self.emit_drops(stats, now);
        }

        self.watch_late(counters, now);
    }

    /// Closes an open wave and writes anything still folded up. For the
    /// end of a run: a sender that was still late when it stopped has a
    /// wave with a duration, not an open bracket.
    pub fn finish(&mut self, stats: &SenderStatsSnapshot, now: Instant) {
        if self.prior.is_none() {
            return;
        }
        if !self.drops.is_empty() {
            self.emit_drops(stats, now);
        }
        if let Some(wave) = self.wave.take() {
            self.emit_wave_over(wave, SendCounters::of(stats), now);
        }
    }

    fn rebase(&mut self, counters: SendCounters, generation: u64, now: Instant) {
        self.generation = generation;
        self.prior = Some(counters);
        self.window = Some((now, counters));
        self.wave = None;
        self.drops = Pending::default();
    }

    /// One [`LATE_WAVE_WINDOW`]'s worth of pacing, judged.
    fn watch_late(&mut self, counters: SendCounters, now: Instant) {
        let Some((began, base)) = self.window else {
            self.window = Some((now, counters));
            return;
        };
        if now.duration_since(began) < LATE_WAVE_WINDOW {
            return;
        }
        self.window = Some((now, counters));

        let packets = counters.packets.saturating_sub(base.packets);
        let late = counters.packets_late.saturating_sub(base.packets_late);
        // A window with no packets in it is a sender between frames, not a
        // sender that is 0% late; judging it would end a wave that is
        // still going on.
        if packets == 0 {
            return;
        }
        let fraction = late as f64 / packets as f64;

        match self.wave.as_mut() {
            Some(wave) => {
                if fraction >= LATE_WAVE_FRACTION {
                    // Only the windows that were actually late are the
                    // wave: the quiet ones below are hysteresis, and
                    // counting them would dilute the percentages of the
                    // thing being reported.
                    wave.packets += packets;
                    wave.packets_late += late;
                    wave.peak_fraction = wave.peak_fraction.max(fraction);
                    wave.last_above = now;
                    wave.quiet_windows = 0;
                    return;
                }
                wave.quiet_windows += 1;
                if wave.quiet_windows >= LATE_WAVE_QUIET_WINDOWS {
                    let wave = self.wave.take().expect("just matched");
                    self.emit_wave_over(wave, counters, now);
                }
            }
            None => {
                if fraction < LATE_WAVE_FRACTION {
                    return;
                }
                self.wave = Some(Wave {
                    began: now,
                    last_above: now,
                    peak_fraction: fraction,
                    packets,
                    packets_late: late,
                    late_ns_max_before: base.late_ns_max,
                    quiet_windows: 0,
                });
                crate::event("late_wave")
                    .about(self.name.as_str())
                    .message(format!(
                        "{:.1}% of this sender's packets are leaving late",
                        fraction * 100.0
                    ))
                    .field("late_pct", round_pct(fraction))
                    .field("packets_late", late)
                    .field("packets", packets)
                    .field("window_ms", LATE_WAVE_WINDOW.as_millis() as u64)
                    .field("late_ns_max", counters.late_ns_max)
                    .emit();
            }
        }
    }

    fn emit_wave_over(&mut self, wave: Wave, counters: SendCounters, now: Instant) {
        let duration_ms = wave.last_above.duration_since(wave.began).as_millis() as u64;
        let overall = if wave.packets > 0 {
            wave.packets_late as f64 / wave.packets as f64
        } else {
            0.0
        };
        crate::event("late_wave_over")
            .about(self.name.as_str())
            .message(format!(
                "the late wave lasted {:.1}s and peaked at {:.1}% of packets",
                duration_ms as f64 / 1000.0,
                wave.peak_fraction * 100.0
            ))
            .field("duration_ms", duration_ms)
            .field("peak_pct", round_pct(wave.peak_fraction))
            .field("mean_pct", round_pct(overall))
            .field("packets_late", wave.packets_late)
            .field("packets", wave.packets)
            // The run's worst single lateness, and what it was before this
            // wave began — the pair says whether the wave set the record.
            .field("late_ns_max", counters.late_ns_max)
            .field("late_ns_max_before", wave.late_ns_max_before)
            .field(
                "ended_ms_ago",
                now.duration_since(wave.last_above).as_millis() as u64,
            )
            .emit();
    }

    fn emit_drops(&mut self, stats: &SenderStatsSnapshot, now: Instant) {
        let span_ms = self
            .drops
            .since
            .map(|since| now.duration_since(since).as_millis() as u64)
            .unwrap_or(0);
        crate::event("sender_drops")
            .about(self.name.as_str())
            .message(format!(
                "{} packet(s) and {} frame slot(s) did not make it out",
                self.drops.packets_lost, self.drops.loss_events
            ))
            .field("packets", self.drops.packets_lost)
            .field("slots_skipped", self.drops.loss_events)
            .field("span_ms", span_ms)
            .field("drops_send_blocked", stats.tx.drops_send_blocked)
            .field("drops_send_error", stats.tx.drops_send_error)
            .field("tx_queue_full", stats.tx.queue_full)
            .field("tx_pool_exhausted", stats.tx.pool_exhausted)
            .field(
                "packets_dropped_queue_full",
                stats.packets_dropped_queue_full,
            )
            .field("packets_dropped_no_buffer", stats.packets_dropped_no_buffer)
            .field("frames_dropped_queue_full", stats.frames_dropped_queue_full)
            .field("packetize_errors", stats.packetize_errors)
            .emit();
        self.drops.clear(now);
    }
}

/// A percentage with one decimal, so a reader sees `5.2` and not
/// `5.199999999999999` — the file is read by people as often as by
/// programs.
fn round_pct(fraction: f64) -> f64 {
    (fraction * 1000.0).round() / 10.0
}
