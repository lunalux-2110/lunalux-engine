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

/// Which grandmaster a disciplined clock is disciplined *to*, in the
/// vocabulary RFC 7273's `a=ts-refclk:ptp=` needs.
///
/// Added by PTP-02. Until then a backend could report *that* it was
/// locked but not to what, so the only honest SDP a locked sender could
/// write was `ptp=traceable`. A receiver cannot check `traceable` against
/// its own grandmaster; naming the clock is what lets a box confirm it
/// and ours agree before it will embed our audio (NMOS-FIX-02).
///
/// This is a structured sibling of [`ClockQuality::source`], not a
/// replacement: `source` stays the human-readable line for logs and the
/// bench UI, this is the machine-readable identity for the SDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrandmasterId {
    /// RFC 7273's clock-source version token, e.g. `IEEE1588-2008`.
    pub version: String,
    /// The grandmaster's EUI-64 as RFC 7273 spells it: eight upper-case
    /// hex octets separated by dashes, e.g.
    /// `00-11-22-FF-FE-33-44-55`. Use [`GrandmasterId::format_eui64`]
    /// rather than spelling it by hand.
    pub identity: String,
    /// The PTP domain. SMPTE ST 2059-2 gear ships on 127.
    pub domain: Option<u8>,
}

impl GrandmasterId {
    /// RFC 7273's spelling of an eight-octet clock identity.
    pub fn format_eui64(id: [u8; 8]) -> String {
        let mut out = String::with_capacity(23);
        for (i, byte) in id.iter().enumerate() {
            if i > 0 {
                out.push('-');
            }
            out.push_str(&format!("{byte:02X}"));
        }
        out
    }
}

/// How much to trust a [`TimeBase`]'s answers.
#[derive(Debug, Clone)]
pub struct ClockQuality {
    pub state: ClockState,
    /// Estimated absolute error vs the network grandmaster, when known.
    pub est_error: Option<Duration>,
    /// Human-readable source, e.g. "system-monotonic", "sw-ptp gm=…".
    pub source: String,
    /// The grandmaster this clock is disciplined to, when it is
    /// disciplined to one it can name. `None` from every free-running
    /// backend, and from a disciplined one that cannot identify its
    /// reference — which must then declare `ptp=traceable`, not `ptp=`.
    pub grandmaster: Option<GrandmasterId>,
}

impl ClockQuality {
    /// The quality of a clock with no external discipline.
    pub fn free_running(source: impl Into<String>) -> ClockQuality {
        ClockQuality {
            state: ClockState::FreeRunning,
            est_error: None,
            source: source.into(),
            grandmaster: None,
        }
    }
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

    /// Nanoseconds since the Unix epoch, or `None` from a backend with no
    /// wallclock (the default).
    ///
    /// **This is never media timing.** Its one sanctioned consumer is the
    /// NTP field of an RTCP Sender Report — and, later, IS-04/IS-05
    /// timestamps; every other question about "when" is answered by
    /// [`TimeBase::now`]. ADR 0014 decided this, and the reason is
    /// measured rather than stylistic: a wallclock is NTP-disciplined, so
    /// it *steps*, and research/01 finding 1 caught `CLOCK_REALTIME`
    /// absorbing a 10 ms step inside a 31 s window on an ordinary
    /// machine. A media clock that can jump backwards by 10 ms is not a
    /// media clock. **Do not reach for this because it is convenient to
    /// have an absolute date on something** — if a new caller appears
    /// that is not an RTCP or NMOS timestamp, that is an ADR, not a call
    /// site.
    ///
    /// A sender whose timebase answers `Some` puts real NTP wallclock in
    /// its Sender Reports, which is what lets a *third party* align our
    /// stream against someone else's. A sender whose timebase answers
    /// `None` keeps M4-02's honest behaviour: the reference clock it
    /// declares, in NTP's format, with an arbitrary epoch. Both are
    /// correct for a free-running `ts-refclk:localmac` declaration, and
    /// both are enough to align two essences of *one* sender, which needs
    /// only consistency (ADR 0014, consequences).
    fn wallclock_ns(&self) -> Option<u64> {
        None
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
        ClockQuality::free_running("system-monotonic")
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        Some(sys::now_ns())
    }

    /// The system wallclock, which on both supported platforms is
    /// `CLOCK_REALTIME` — read through `std::time::SystemTime` rather than
    /// per-platform FFI, because unlike the monotonic side there is no
    /// Darwin hazard to route around here and std names exactly the clock
    /// ADR 0014 asks for. Before the Unix epoch (a machine whose clock has
    /// not been set at all) reads as `None` rather than as a wrapped
    /// number.
    fn wallclock_ns(&self) -> Option<u64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|since| since.as_nanos().min(u64::MAX as u128) as u64)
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

    /// ADR 0014: the wallclock is a real date, it advances, and it is not
    /// the media clock. Checked against `SystemTime` directly — the point
    /// is that this reads the same clock, not that it reads *a* clock.
    #[test]
    fn system_timebase_reports_a_real_unix_wallclock() {
        let tb = SystemTimeBase::new();
        let ns = tb.wallclock_ns().expect("a real machine has a wallclock");
        let std_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos() as u64;
        assert!(
            ns.abs_diff(std_ns) < 1_000_000_000,
            "wallclock {ns} is not within a second of SystemTime's {std_ns}"
        );
        // Sanity on the scale: seconds, not milliseconds or microseconds.
        // 2020-01-01 as a floor, year 2200 as a ceiling.
        assert!((1_577_836_800..7_258_118_400).contains(&(ns / 1_000_000_000)));
    }

    /// The wallclock and the media clock are different clocks, and nothing
    /// may quietly substitute one for the other: `now()` is nanoseconds
    /// since *process start*, so the two cannot be confused numerically
    /// either.
    #[test]
    fn the_wallclock_is_not_the_media_clock() {
        let tb = SystemTimeBase::new();
        let media = tb.now().0 as u64;
        let wall = tb.wallclock_ns().unwrap();
        assert!(
            wall > media * 1_000,
            "a media time of {media} ns since process start should be nowhere \
             near a wallclock of {wall} ns since 1970"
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
                ClockQuality::free_running("no-raw-clock")
            }
        }
        assert!(NoRawClock.media_time_from_raw_ns(123).is_none());
        assert!(
            NoRawClock.wallclock_ns().is_none(),
            "the default answer to 'what is the date' is 'I do not know'"
        );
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
