//! A clock that only moves when a test moves it.
//!
//! `timebase-trait.md` rule 4: "Tests use a `MockTimeBase` (manual advance) —
//! any engine logic that can't run against the mock is wrongly coupled to
//! real time." This is that mock, and it is the promise being kept.
//!
//! Compiled only with the `mock` feature (plus this crate's own tests), so
//! production builds don't carry test scaffolding in their public API. A
//! consumer that wants it says so:
//!
//! ```toml
//! [dev-dependencies]
//! lunalux-timebase = { workspace = true, features = ["mock"] }
//! ```

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use crate::{ClockQuality, ClockState, GrandmasterId, MediaTime, TimeBase};

/// A [`TimeBase`] whose "now" is whatever was last written to it.
///
/// Moving the clock takes `&self` (the time lives in an atomic), so a test
/// can hold an `Arc<MockTimeBase>` and drive it while a session under test
/// holds the same clock as an `Arc<dyn TimeBase>`.
///
/// Defaults to `ClockState::FreeRunning` at t=0, which is the state
/// receive-side code must work correctly in (rule 3) and therefore the
/// state tests should exercise by default.
#[derive(Debug)]
pub struct MockTimeBase {
    now_ns: AtomicI64,
    state: ClockState,
    est_error: Option<Duration>,
    source: String,
    grandmaster: Option<GrandmasterId>,
    /// The wallclock reading this mock reports at `now() == 0`, or `None`
    /// (the default) for a mock with no wallclock at all. See
    /// [`MockTimeBase::with_wallclock`].
    wallclock_origin_ns: Option<u64>,
}

impl MockTimeBase {
    /// A free-running mock clock reading zero.
    pub fn new() -> Self {
        Self::at(MediaTime(0))
    }

    /// A free-running mock clock reading `start`.
    pub fn at(start: MediaTime) -> Self {
        Self {
            now_ns: AtomicI64::new(start.0),
            state: ClockState::FreeRunning,
            est_error: None,
            source: "mock".to_string(),
            grandmaster: None,
            wallclock_origin_ns: None,
        }
    }

    /// Report a different lock state (and, for `Locked`/`Holdover`, an
    /// estimated error) from [`TimeBase::quality`]. The time itself is
    /// unaffected — this is for testing consumers of quality reporting.
    pub fn with_quality(mut self, state: ClockState, est_error: Option<Duration>) -> Self {
        self.state = state;
        self.est_error = est_error;
        self
    }

    /// Report a grandmaster from [`TimeBase::quality`], as a
    /// PTP-disciplined backend does — what a test needs to drive the
    /// `ts-refclk:ptp=` path without a network.
    pub fn with_grandmaster(mut self, grandmaster: Option<GrandmasterId>) -> Self {
        self.grandmaster = grandmaster;
        self
    }

    /// Report a different `source` string from [`TimeBase::quality`].
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    /// Give this mock a wallclock (ADR 0014), reading `at_zero_ns`
    /// nanoseconds since the Unix epoch at the instant this clock reads
    /// zero and advancing with it.
    ///
    /// Off by default, because `None` is the state a backend without a
    /// wallclock reports and therefore the one a consumer must handle. A
    /// test that wants to see real NTP fields in a Sender Report says so.
    pub fn with_wallclock(mut self, at_zero_ns: u64) -> Self {
        self.wallclock_origin_ns = Some(at_zero_ns);
        self
    }

    /// Set the time this clock reports.
    ///
    /// Nothing stops a test from moving the clock backwards: the mock is
    /// deliberately not monotonic-by-construction, so that code claiming to
    /// tolerate a clock step can be made to prove it.
    pub fn set(&self, now: MediaTime) {
        self.now_ns.store(now.0, Ordering::Release);
    }

    /// Move the clock forward by `by`, saturating rather than wrapping at
    /// [`i64::MAX`] (a test that overflows the nanosecond range has already
    /// gone wrong; it should not do so silently).
    pub fn advance(&self, by: Duration) {
        self.advance_ns(by.as_nanos().min(i64::MAX as u128) as i64);
    }

    /// Move the clock forward by `ns` nanoseconds (negative steps back).
    pub fn advance_ns(&self, ns: i64) {
        let mut current = self.now_ns.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(ns);
            match self.now_ns.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }
}

impl Default for MockTimeBase {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeBase for MockTimeBase {
    fn now(&self) -> MediaTime {
        MediaTime(self.now_ns.load(Ordering::Acquire))
    }

    fn quality(&self) -> ClockQuality {
        ClockQuality {
            state: self.state,
            est_error: self.est_error,
            source: self.source.clone(),
            grandmaster: self.grandmaster.clone(),
        }
    }

    fn wallclock_ns(&self) -> Option<u64> {
        let origin = self.wallclock_origin_ns?;
        Some(origin.saturating_add_signed(self.now().0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn starts_at_zero_and_only_moves_when_told() {
        let tb = MockTimeBase::new();
        assert_eq!(tb.now(), MediaTime(0));
        assert_eq!(tb.now(), MediaTime(0), "a mock clock does not drift");

        tb.advance(Duration::from_millis(16));
        assert_eq!(tb.now(), MediaTime(16_000_000));
        tb.advance_ns(700);
        assert_eq!(tb.now(), MediaTime(16_000_700));
        tb.set(MediaTime(-5));
        assert_eq!(tb.now(), MediaTime(-5), "steps backwards are allowed");
    }

    #[test]
    fn advance_saturates_instead_of_wrapping() {
        let tb = MockTimeBase::at(MediaTime(i64::MAX - 10));
        tb.advance(Duration::from_secs(1));
        assert_eq!(tb.now(), MediaTime(i64::MAX));
    }

    #[test]
    fn defaults_to_free_running_and_reports_what_it_was_told() {
        let tb = MockTimeBase::new();
        assert_eq!(tb.quality().state, ClockState::FreeRunning);
        assert_eq!(tb.quality().source, "mock");

        let tb = MockTimeBase::new()
            .with_quality(ClockState::Locked, Some(Duration::from_nanos(200)))
            .with_source("mock gm=test");
        assert_eq!(tb.quality().state, ClockState::Locked);
        assert_eq!(tb.quality().est_error, Some(Duration::from_nanos(200)));
        assert_eq!(tb.quality().source, "mock gm=test");
    }

    /// A mock has no wallclock unless a test asks for one, and when it
    /// does the wallclock advances with the mock rather than sitting still.
    #[test]
    fn the_wallclock_is_opt_in_and_moves_with_the_clock() {
        assert_eq!(MockTimeBase::new().wallclock_ns(), None);

        let tb = MockTimeBase::new().with_wallclock(1_700_000_000_000_000_000);
        assert_eq!(tb.wallclock_ns(), Some(1_700_000_000_000_000_000));
        tb.advance(Duration::from_millis(250));
        assert_eq!(tb.wallclock_ns(), Some(1_700_000_000_250_000_000));
        tb.set(MediaTime(-1_000_000));
        assert_eq!(
            tb.wallclock_ns(),
            Some(1_699_999_999_999_000_000),
            "a step backwards steps the wallclock back too"
        );
    }

    /// The point of the interior mutability: a driver thread advances the
    /// clock while the code under test holds it as `Arc<dyn TimeBase>`.
    #[test]
    fn drivable_through_a_shared_reference() {
        let mock = Arc::new(MockTimeBase::new());
        let clock: Arc<dyn TimeBase> = Arc::clone(&mock) as Arc<dyn TimeBase>;
        mock.advance(Duration::from_micros(41));
        assert_eq!(clock.now(), MediaTime(41_000));
    }
}
