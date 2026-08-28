//! One answer to "what time is it?" for the whole engine — with honesty
//! about how good that answer is.
//!
//! No other crate touches OS clock APIs; everything consumes [`TimeBase`].
//! Contract: `../lunalux-meta/interfaces/timebase-trait.md` (Status: DRAFT —
//! this crate is its reference). Goal doc:
//! `../lunalux-meta/goals/lunalux-timebase.md`. See ADR 0006 for the
//! PTP/IPMX strategy this design serves.
//!
//! # The Darwin `CLOCK_MONOTONIC` hazard
//!
//! **Never read `CLOCK_MONOTONIC` on Darwin for media time — including via
//! anything that might one day sit on it, like a future `std::time::Instant`
//! that stops guaranteeing what it happens to guarantee today.** It tracks
//! `CLOCK_REALTIME` (NTP-disciplined), diverges from the free-running
//! hardware counter by hundreds of ppm, and was measured absorbing a 10 ms
//! step inside a 31 s window on an ordinary, unremarkable machine. See
//! `../lunalux-meta/research/01-macos-clocks-and-timers.md` (finding 1) for
//! the measurements. `SystemTimeBase` instead reads `mach_absolute_time`
//! directly, scaled by `mach_timebase_info` (`sys::darwin`); on Linux it
//! reads `CLOCK_MONOTONIC_RAW` (`sys::linux`), the matching
//! no-frequency-correction clock. **This is the only place in the workspace
//! that may read an OS clock API** — every other crate consumes
//! [`TimeBase`].

use std::time::Duration;

mod sys;

/// The manual-advance test clock timebase-trait.md rule 4 promises. Behind
/// the `mock` feature so production builds don't ship test scaffolding;
/// always compiled for this crate's own tests.
#[cfg(any(feature = "mock", test))]
pub mod mock;

#[cfg(any(feature = "mock", test))]
pub use mock::MockTimeBase;

/// Nanoseconds in the shared media timebase.
///
/// TAI-like when PTP-locked; arbitrary-but-monotonic when free-running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MediaTime(pub i64);

/// Lock state of a clock backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockState {
    /// Disciplined to the network grandmaster.
    Locked,
    /// Was locked; currently coasting on its last correction.
    Holdover,
    /// No external discipline. The macOS day-one reality — receive-side code
    /// must work correctly in this state (timebase-trait.md rule 3).
    FreeRunning,
}

/// How much to trust a [`TimeBase`]'s answers.
#[derive(Debug, Clone)]
pub struct ClockQuality {
    pub state: ClockState,
    /// Estimated absolute error vs the network grandmaster, when known.
    pub est_error: Option<Duration>,
    /// Human-readable source, e.g. "system-monotonic", "sw-ptp gm=…".
    pub source: String,
}

/// The clock contract every engine component consumes.
///
/// `now()` must be cheap and lock-light — it is called on hot paths.
pub trait TimeBase: Send + Sync {
    fn now(&self) -> MediaTime;
    fn quality(&self) -> ClockQuality;

    /// The raw platform monotonic-clock reading, in nanoseconds, that
    /// `now()` is derived from *right now* — `None` for a backend with no
    /// real clock underneath it (e.g. a manually-advanced test clock).
    ///
    /// Exists so a caller holding a timestamp taken independently in the
    /// *same* raw clock domain — the motivating case is a kernel receive
    /// timestamp read out of `recvmsg` control data — can anchor it into
    /// this backend's `MediaTime` via [`TimeBase::media_time_from_raw_ns`]
    /// without this trait ever naming which raw clock that domain is
    /// (`mach_absolute_time` on Darwin, `CLOCK_MONOTONIC_RAW` on Linux —
    /// see the crate-level docs). A backend overriding this must read the
    /// exact same clock its `now()` does, at the same scale.
    fn raw_clock_ns(&self) -> Option<u64> {
        None
    }

    /// Map a nanosecond reading from [`TimeBase::raw_clock_ns`]'s clock
    /// domain, taken in the past, into this backend's `MediaTime`.
    ///
    /// Works by bracketing `raw_ns` against a fresh `(now(), raw_clock_ns())`
    /// pair taken back-to-back and carrying the difference: `raw_ns` is
    /// necessarily at or before the live raw reading, so `raw_ns -
    /// live_raw_ns` is a (non-positive) offset that applies equally to
    /// `now()` because both clocks tick at the same rate over a window this
    /// short — microseconds in the receive-timestamp case, never more than
    /// the scheduling gap between the two calls. `None` when this backend
    /// exposes no raw clock to anchor against.
    fn media_time_from_raw_ns(&self, raw_ns: u64) -> Option<MediaTime> {
        let live_raw_ns = self.raw_clock_ns()?;
        let live_media = self.now();
        let delta_ns = raw_ns as i64 - live_raw_ns as i64;
        Some(MediaTime(live_media.0.saturating_add(delta_ns)))
    }
}

/// Backend (a): the free-running system monotonic clock.
///
/// Epoch is process-start. Quality honestly reports `FreeRunning` — this is
/// the M0/M1 backend and the permanent fallback on every platform. Reads
/// the raw hardware counter directly (the crate-private `sys` module)
/// rather than going through `std::time::Instant` — see the crate-level
/// docs for why that distinction matters on Darwin.
pub struct SystemTimeBase {
    origin_ns: u64,
}

impl SystemTimeBase {
    pub fn new() -> Self {
        Self {
            origin_ns: sys::now_ns(),
        }
    }
}

impl Default for SystemTimeBase {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeBase for SystemTimeBase {
    fn now(&self) -> MediaTime {
        let elapsed_ns = sys::now_ns().saturating_sub(self.origin_ns);
        MediaTime(elapsed_ns.min(i64::MAX as u64) as i64)
    }

    fn quality(&self) -> ClockQuality {
        ClockQuality {
            state: ClockState::FreeRunning,
            est_error: None,
            source: "system-monotonic".to_string(),
        }
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        Some(sys::now_ns())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_timebase_is_monotonic() {
        let tb = SystemTimeBase::new();
        let a = tb.now();
        let b = tb.now();
        assert!(b >= a);
    }

    #[test]
    fn system_timebase_reports_free_running() {
        let tb = SystemTimeBase::new();
        assert_eq!(tb.quality().state, ClockState::FreeRunning);
    }

    #[test]
    fn system_timebase_exposes_a_raw_clock() {
        let tb = SystemTimeBase::new();
        let a = tb
            .raw_clock_ns()
            .expect("SystemTimeBase always has a raw clock");
        let b = tb
            .raw_clock_ns()
            .expect("SystemTimeBase always has a raw clock");
        assert!(b >= a);
    }

    /// A raw reading taken "now" must map back to (approximately) `now()`.
    #[test]
    fn media_time_from_raw_ns_round_trips_a_live_reading() {
        let tb = SystemTimeBase::new();
        let raw = tb.raw_clock_ns().unwrap();
        let mapped = tb.media_time_from_raw_ns(raw).expect("has a raw clock");
        let now = tb.now();
        // Several calls happened between the raw read and `now()`, so allow
        // a generous window — this guards the arithmetic, not scheduler
        // jitter.
        assert!(
            (now.0 - mapped.0).abs() < 10_000_000,
            "mapped {mapped:?} vs now {now:?}"
        );
    }

    /// A raw reading taken slightly in the past must map to a `MediaTime`
    /// slightly before `now()`, by the same amount — this is the exact
    /// shape a kernel receive timestamp arrives in.
    #[test]
    fn media_time_from_raw_ns_preserves_a_past_offset() {
        let tb = SystemTimeBase::new();
        let past_raw = tb.raw_clock_ns().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let mapped = tb.media_time_from_raw_ns(past_raw).unwrap();
        let now = tb.now();
        let observed_gap_ns = now.0 - mapped.0;
        assert!(
            (3_000_000..50_000_000).contains(&observed_gap_ns),
            "expected roughly a 5ms-old reading to map ~5ms behind now(), got {observed_gap_ns} ns"
        );
    }

    /// A backend that never overrides `raw_clock_ns` (the default) must
    /// decline to anchor rather than inventing a mapping.
    #[test]
    fn media_time_from_raw_ns_is_none_without_a_raw_clock() {
        struct NoRawClock;
        impl TimeBase for NoRawClock {
            fn now(&self) -> MediaTime {
                MediaTime(0)
            }
            fn quality(&self) -> ClockQuality {
                ClockQuality {
                    state: ClockState::FreeRunning,
                    est_error: None,
                    source: "no-raw-clock".to_string(),
                }
            }
        }
        assert!(NoRawClock.media_time_from_raw_ns(123).is_none());
    }

    /// Scaling sanity: a wall-clock sleep should read back as roughly the
    /// same `MediaTime` delta. The tolerance is generous on purpose — this
    /// guards against a gross scaling bug (e.g. an off-by-`numer/denom`
    /// error that reports minutes for milliseconds), not scheduler jitter,
    /// which CI can add tens of ms of on its own.
    #[test]
    fn system_timebase_scaling_matches_wall_clock() {
        let tb = SystemTimeBase::new();
        let before = tb.now();
        std::thread::sleep(Duration::from_millis(20));
        let after = tb.now();

        let elapsed_ns = after.0 - before.0;
        assert!(
            elapsed_ns > 1_000_000,
            "20ms sleep read back as {elapsed_ns} ns, suspiciously little"
        );
        assert!(
            elapsed_ns < 2_000_000_000,
            "20ms sleep read back as {elapsed_ns} ns, suspiciously much"
        );
    }

    /// Read-cost smoke test, not a benchmark gate: a regression canary
    /// against TR-01's ~8 ns/read finding. Catches a backend accidentally
    /// gaining a syscall, lock, or allocation per read; it is not tight
    /// enough to catch smaller regressions, nor should it be — that's what
    /// `lunalux-timelab` is for.
    #[test]
    #[ignore = "asserts the mean cost of TimeBase::now() stays under \
                1000ns/call over 100k iterations; CPU contention on a \
                shared/virtualized runner can inflate a hot loop's measured \
                throughput regardless of the implementation"]
    fn system_timebase_reads_stay_cheap() {
        let tb = SystemTimeBase::new();
        // Warm up (first read may pay for one-time setup, e.g. the cached
        // Darwin timebase-info query).
        for _ in 0..1_000 {
            std::hint::black_box(tb.now());
        }

        let iterations = 100_000u32;
        let start = tb.now();
        for _ in 0..iterations {
            std::hint::black_box(tb.now());
        }
        let end = tb.now();

        let per_read_ns = (end.0 - start.0) as f64 / f64::from(iterations);
        assert!(
            per_read_ns < 1_000.0,
            "average read cost {per_read_ns:.1} ns/read, expected roughly \
             single-digit-to-low-hundreds ns (TR-01 measured ~8 ns)"
        );
    }
}
