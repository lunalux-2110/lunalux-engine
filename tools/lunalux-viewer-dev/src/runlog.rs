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

use std::time::{Duration, Instant};

use lunalux_log::{Name, Record, ViewerCounters};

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
}

/// The viewer's half of the run log: when the last tick was, and what was
/// true at it.
pub(crate) struct RunLog {
    started: Instant,
    last_tick: Option<Instant>,
    seen: Vec<Seen>,
}

impl RunLog {
    pub fn new(now: Instant) -> RunLog {
        RunLog {
            started: now,
            last_tick: None,
            seen: Vec::new(),
        }
    }

    /// Records this pass, if it is time to. Cheap to call every pass.
    pub fn tick(&mut self, streams: &[RunningSource], views: &[StreamView], now: Instant) {
        if !lunalux_log::is_on() {
            return;
        }
        // Transitions are checked at tick cadence too, not on every pass:
        // `link()` and `note()` both build a `String`, and a signal going
        // is a two-second judgement (`viewstats::SIGNAL_LOST_AFTER`), so a
        // second's resolution loses nothing and costs the render thread
        // nothing between ticks.
        if self
            .last_tick
            .is_some_and(|last| now.duration_since(last) < TICK)
        {
            return;
        }
        self.last_tick = Some(now);
        self.seen.resize_with(views.len(), Seen::default);

        let elapsed_ms = now.duration_since(self.started).as_millis() as u64;
        for ((stream, view), seen) in streams.iter().zip(views).zip(&mut self.seen) {
            let label = Name::new(stream.label());
            let stats = &view.stats;
            let signal = stats.signal(now);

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

            lunalux_log::log(Record::ReceiverTick {
                name: label,
                elapsed_ms,
                stats: stream.stats(),
                drain: stream.receiver().drain(),
            });

            if seen.signal != Some(signal) {
                // Not on the very first tick for a stream that has never
                // seen a frame: "no signal yet, 0s in" is the starting
                // condition of every run, not an event in it.
                let worth_saying = seen.signal.is_some() || signal != SignalState::NeverSeen;
                if worth_saying {
                    lunalux_log::event("signal")
                        .about(stream.label())
                        .message(signal_sentence(signal, stats.frames_shown()))
                        .field("state", signal_word(signal))
                        .field("frames_shown", stats.frames_shown())
                        .emit();
                }
                seen.signal = Some(signal);
            }

            // V-03: the card's own wording, so the file and the screen say
            // the same thing about the same cable.
            let note = stream.receiver().link().and_then(|link| link.note());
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
            "signal lost after {frames_shown} frames — nothing has reached the screen for over {}s",
            crate::viewstats::SIGNAL_LOST_AFTER.as_secs()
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
}
