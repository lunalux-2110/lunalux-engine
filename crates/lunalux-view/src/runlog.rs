//! What the viewer puts in a run log, and how often (L-01).
//!
//! The render thread comes round sixty times a second and the log wants
//! one tick a second, so the rate limiting lives here rather than being
//! scattered through `render.rs`. Everything in this module is behind the
//! same gate: with `--log` off, [`RunLog::tick`] is one relaxed atomic
//! load per pass and nothing else.
//!
//! Three kinds of line come out of a viewer run:
//!
//! - **`viewer_tick`** — what the overlay is showing: frames on the
//!   screen, gaps, damage, the two rates, and V-01's signal state.
//! - **`receiver_tick`** — the session counters behind them, the same
//!   struct `probe live` logs. A three-stream run's evidence is these,
//!   and the owner's screenshot was these.
//! - **`event`** — the transitions: a signal lost or returned (V-01), and
//!   the link watch's verdict in the no-signal card's own wording (V-03).
//!
//! Transitions are logged when they *change*. A file repeating "still no
//! signal" once a second would bury the one line that says when it went.
//!
//! S-01 adds a fourth thing, on a different clock: a
//! [`lunalux_log::ReceiverWatch`] per stream, asked on **every render
//! pass** rather than every second, so a damaged frame, a frame the
//! viewer never got, or a sequence resync lands in the file at the moment
//! it happened. The gate is checked before any of it, so a viewer run
//! without `--log` still costs one relaxed atomic load per pass.
//!
//! A viewer log therefore carries two verdicts about the signal and they
//! are not redundant: `signal` is V-01's — has a picture reached the
//! *screen* — and `stream_signal` is the watch's — is the *session* still
//! completing frames. A glitch that shows in one and not the other has
//! told you which half of the chain it was in, which is the whole reason
//! S-01 exists.

use std::time::{Duration, Instant};

use lunalux_log::{Name, ReceiverWatch, Record, ViewerCounters};

use crate::app::StreamView;
use crate::source::RunningSource;
use crate::viewstats::SignalState;

/// One tick a second, matching what `probe live` and `pattern` write and
/// what the tools already print to a screen.
const TICK: Duration = Duration::from_secs(1);

/// Per-stream state the log needs to spot a change.
#[derive(Default)]
struct Seen {
    signal: Option<SignalState>,
    link_note: Option<String>,
    /// Whether the receive thread's re-join of this stream (R-50) has been
    /// written down: once, the first time it happens.
    said_rejoin: bool,
    /// The running totals at the last tick, which this tick's `stages`
    /// record is the difference of (TOOL-05).
    stages: StageTotals,
}

/// Running totals behind a tile's `stages` record (TOOL-05): for each
/// stage, how many frames went through it and the nanoseconds they spent
/// there, since the stream started. A record is the difference of two of
/// these, so it says what *this* second cost rather than the run so far.
#[derive(Default, Clone, Copy)]
struct StageTotals {
    /// First packet arrived → frame handed to the wall: a raw tile's
    /// reassembly, and a compressed tile's (TOOL-08) with its decode in it.
    receive: (u64, u64),
    /// A compressed frame's wait for its decoder — a part of `receive`.
    decode_wait: (u64, u64),
    /// The decode itself, also a part of `receive`.
    decode: (u64, u64),
    /// The frame's copy into the GPU's staging ring.
    upload: (u64, u64),
    /// Recording and submitting its unpack pass.
    dispatch: (u64, u64),
}

/// A tile's `receive` totals. One stage, one meaning (TOOL-08): a
/// compressed tile's own first-packet-to-hand-over meter, else the raw
/// session's arrival→delivery latency.
fn receive_of(
    latency: &lunalux_stream::LatencySnapshot,
    coded: Option<&lunalux_stream::CodedSessionStatsSnapshot>,
) -> (u64, u64) {
    match coded {
        Some(c) => (c.receive.count, c.receive.total_ns),
        None => (
            latency.samples,
            latency.mean_ns.unwrap_or(0).saturating_mul(latency.samples),
        ),
    }
}

impl StageTotals {
    fn of(stream: &RunningSource, view: &StreamView) -> StageTotals {
        let latency = stream.stats().latency;
        let coded = stream.coded_stats();
        let upload = view.stats.upload();
        StageTotals {
            receive: receive_of(&latency, coded.as_ref()),
            decode_wait: coded
                .as_ref()
                .map_or((0, 0), |c| (c.decode_wait.count, c.decode_wait.total_ns)),
            decode: coded
                .as_ref()
                .map_or((0, 0), |c| (c.decode.count, c.decode.total_ns)),
            upload: (upload.frames, upload.upload_ns),
            dispatch: (upload.frames, upload.dispatch_ns),
        }
    }

    /// Each stage's mean since `before`, in milliseconds per frame, in the
    /// order a frame passes through them. A stage no frame went through is
    /// left out.
    fn since(&self, before: &StageTotals) -> Vec<(&'static str, f64)> {
        let mean = |now: (u64, u64), then: (u64, u64)| {
            let frames = now.0.saturating_sub(then.0);
            (frames > 0).then(|| now.1.saturating_sub(then.1) as f64 / frames as f64 / 1e6)
        };
        [
            ("receive", mean(self.receive, before.receive)),
            ("decode_wait", mean(self.decode_wait, before.decode_wait)),
            ("decode", mean(self.decode, before.decode)),
            ("upload", mean(self.upload, before.upload)),
            ("dispatch", mean(self.dispatch, before.dispatch)),
        ]
        .into_iter()
        .filter_map(|(stage, ms)| ms.map(|ms| (stage, ms)))
        .collect()
    }
}

/// The viewer's half of the run log: when the last tick was, and what was
/// true at it.
pub(crate) struct RunLog {
    started: Instant,
    last_tick: Option<Instant>,
    seen: Vec<Seen>,
    /// One per stream, in the same order, rebuilt only when the set of
    /// streams itself changes — which is a topology change and not
    /// something a render pass does.
    watching: Vec<ReceiverWatch>,
}

impl RunLog {
    pub fn new(now: Instant) -> RunLog {
        RunLog {
            started: now,
            last_tick: None,
            seen: Vec::new(),
            watching: Vec::new(),
        }
    }

    /// Writes out anything a watch was still holding. For the end of a
    /// run, so a viewer closed mid-glitch still carries it.
    pub fn finish(&mut self, now: Instant) {
        if !lunalux_log::is_on() {
            return;
        }
        for watch in &mut self.watching {
            watch.finish(now);
        }
    }

    /// Records this pass, if it is time to. Cheap to call every pass.
    pub fn tick(
        &mut self,
        streams: &[std::sync::Arc<RunningSource>],
        views: &[StreamView],
        now: Instant,
    ) {
        if !lunalux_log::is_on() {
            return;
        }
        // S-01's half, on every pass: the counters a glitch moves, watched
        // at the render thread's own resolution so the file says *when*.
        if self.watching.len() != streams.len() {
            self.watching = streams
                .iter()
                .map(|stream| ReceiverWatch::new(stream.label()))
                .collect();
        }
        for (stream, watch) in streams.iter().zip(&mut self.watching) {
            watch.observe(&stream.stats(), now);
        }
        // MV-23: the screen's own verdict, on every pass. A picture goes
        // black a tenth of a second after its last frame, so a second's
        // resolution would say when to within ten of those — and the
        // bench measures that moment from this file. The event is written
        // only on a change, so a steady pass costs a comparison.
        self.seen.resize_with(views.len(), Seen::default);
        for ((stream, view), seen) in streams.iter().zip(views).zip(&mut self.seen) {
            let signal = view.signal;
            if seen.signal != Some(signal) {
                // Not on the very first pass for a stream that has never
                // seen a frame: "no signal yet, 0s in" is the starting
                // condition of every run, not an event in it.
                let worth_saying = seen.signal.is_some() || signal != SignalState::NeverSeen;
                if worth_saying {
                    let stats = &view.stats;
                    lunalux_log::event("signal")
                        .about(stream.label())
                        .message(signal_sentence(signal, stats.frames_shown()))
                        .field("state", signal_word(signal))
                        .field("frames_shown", stats.frames_shown())
                        .field(
                            "since_last_frame_ms",
                            stats.last_frame_at().map_or(0, |at| {
                                now.saturating_duration_since(at).as_millis() as u64
                            }),
                        )
                        .field(
                            "since_last_arrival_ms",
                            stats.last_arrival_at().map_or(0, |at| {
                                now.saturating_duration_since(at).as_millis() as u64
                            }),
                        )
                        .field(
                            "no_picture_after_ms",
                            crate::viewstats::no_picture_after(stats.shown_period()).as_millis()
                                as u64,
                        )
                        .emit();
                }
                seen.signal = Some(signal);
            }
        }
        // The rest at tick cadence: `link()` and `note()` both build a
        // `String`, and none of it is a judgement a second's resolution
        // loses anything on.
        if self
            .last_tick
            .is_some_and(|last| now.duration_since(last) < TICK)
        {
            return;
        }
        self.last_tick = Some(now);

        let elapsed_ms = now.duration_since(self.started).as_millis() as u64;
        for ((stream, view), seen) in streams.iter().zip(views).zip(&mut self.seen) {
            let label = Name::new(stream.label());
            let stats = &view.stats;
            let signal = view.signal;

            lunalux_log::log(Record::ViewerTick {
                name: label,
                elapsed_ms,
                view: ViewerCounters {
                    frames_shown: stats.frames_shown(),
                    index_gaps: stats.index_gaps(),
                    largest_gap: stats.largest_gap(),
                    damaged_frames: stats.damaged_frames(),
                    width: stats.geometry().map(|(w, _)| w),
                    height: stats.geometry().map(|(_, h)| h),
                    display_fps: stats.display_fps(),
                    stream_fps: stats.stream_fps(),
                    signal: signal_word(signal),
                    since_last_frame_ms: stats
                        .last_frame_at()
                        .map(|at| now.saturating_duration_since(at).as_millis() as u64),
                },
            });

            // TOOL-05: where this tile's frames spent the second, in the
            // shape every producer writes, for Bench's Timing page.
            let totals = StageTotals::of(stream, view);
            lunalux_log::stages(
                stream.label(),
                stats.stream_fps().map(|fps| 1000.0 / fps),
                &totals.since(&seen.stages),
            );
            seen.stages = totals;

            let receiver = stream.stats();
            lunalux_log::log(Record::ReceiverTick {
                name: label,
                elapsed_ms,
                stats: receiver,
                // A compressed stream keeps no drain meter; the run log
                // gets the default rather than a number nothing measured.
                drain: stream.drain().unwrap_or_default(),
            });

            // R-50: a join that heard nothing for a second is made again by
            // the receive thread itself. Said once; the count is in every
            // tick.
            if receiver.rx.rejoins > 0 && !seen.said_rejoin {
                lunalux_log::event("join_retaken")
                    .about(stream.label())
                    .message("nothing arrived in the first second; joined the group again")
                    .emit();
                seen.said_rejoin = true;
            }

            // V-03: the card's own wording, so the file and the screen say
            // the same thing about the same cable.
            let note = stream.link().and_then(|link| link.note());
            if note != seen.link_note {
                lunalux_log::event("link_watch")
                    .about(stream.label())
                    .message(note.clone().unwrap_or_else(|| {
                        "the interface is present and nothing has happened to it".to_string()
                    }))
                    .emit();
                seen.link_note = note;
            }
        }
    }
}

/// V-01's three states, as one stable word each for a machine reading the
/// file.
fn signal_word(state: SignalState) -> &'static str {
    match state {
        SignalState::NeverSeen => "never_seen",
        SignalState::Live => "live",
        SignalState::Lost => "lost",
    }
}

/// The same three states as a sentence for a person reading the file.
fn signal_sentence(state: SignalState, frames_shown: u64) -> String {
    match state {
        SignalState::NeverSeen => "no signal yet — nothing has reached the screen".to_string(),
        SignalState::Live => format!("signal is live — {frames_shown} frames shown so far"),
        SignalState::Lost => format!(
            "signal lost after {frames_shown} frames — no new frame, so the picture is black"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_signal_state_has_a_stable_word_and_a_sentence() {
        for state in [SignalState::NeverSeen, SignalState::Live, SignalState::Lost] {
            let word = signal_word(state);
            assert!(!word.is_empty());
            // A word a machine can key off: lower case, no spaces.
            assert_eq!(word, word.to_lowercase());
            assert!(!word.contains(' '), "{word} is not one token");
            assert!(!signal_sentence(state, 42).is_empty());
        }
    }

    #[test]
    fn the_lost_sentence_says_how_much_was_shown_and_how_long_it_has_been() {
        let said = signal_sentence(SignalState::Lost, 1234);
        assert!(said.contains("1234"), "{said}");
        assert!(said.contains('s'), "{said}");
    }

    #[test]
    fn a_run_log_with_the_gate_closed_does_nothing_at_all() {
        // The costed claim, as a test: no panic, no state change, no
        // reliance on there being any streams at all.
        assert!(!lunalux_log::is_on());
        let mut log = RunLog::new(Instant::now());
        for _ in 0..1_000 {
            log.tick(&[], &[], Instant::now());
        }
        assert!(log.last_tick.is_none(), "a closed gate still ticked");
    }

    /// TOOL-05: a `stages` record is the last second's means, not the run's
    /// — a 40 ms stall in second 30 must read as 40 ms in second 30 — and
    /// a stage nothing went through this second is left out.
    #[test]
    fn a_stages_record_is_the_seconds_mean_per_stage_in_pipeline_order() {
        let before = StageTotals {
            receive: (60, 60 * 16_000_000),
            upload: (60, 60 * 500_000),
            dispatch: (60, 60 * 100_000),
            ..StageTotals::default()
        };
        // The next second: 60 more frames, receive slower at 20 ms each,
        // upload unchanged; nothing compressed.
        let after = StageTotals {
            receive: (120, 60 * 16_000_000 + 60 * 20_000_000),
            upload: (120, 120 * 500_000),
            dispatch: (120, 120 * 100_000),
            ..StageTotals::default()
        };
        let stages = after.since(&before);
        let names: Vec<_> = stages.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["receive", "upload", "dispatch"]);
        let ms = |name| stages.iter().find(|(n, _)| *n == name).unwrap().1;
        assert!((ms("receive") - 20.0).abs() < 1e-9, "{stages:?}");
        assert!((ms("upload") - 0.5).abs() < 1e-9, "{stages:?}");
        assert!((ms("dispatch") - 0.1).abs() < 1e-9, "{stages:?}");
        // A second in which no frame arrived says nothing.
        assert!(after.since(&after).is_empty());
    }

    /// TOOL-08: a compressed tile has a `receive` stage too — its own
    /// meter, first packet to hand-over — so a raw tile and a PyroWave one
    /// are compared by the same stage. The raw session's latency, which a
    /// compressed tile does not keep, is not read for it.
    #[test]
    fn a_compressed_tiles_receive_is_its_own_first_packet_to_hand_over() {
        let mut coded = lunalux_stream::CodedSessionStatsSnapshot::default();
        coded.receive.count = 60;
        coded.receive.total_ns = 60 * 21_000_000;
        let raw = lunalux_stream::LatencySnapshot {
            samples: 60,
            mean_ns: Some(16_000_000),
            ..Default::default()
        };
        assert_eq!(receive_of(&raw, Some(&coded)), (60, 60 * 21_000_000));
        assert_eq!(receive_of(&raw, None), (60, 60 * 16_000_000));
    }
}
