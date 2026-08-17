//! One answer to "what time is it?" for the whole engine — with honesty
//! about how good that answer is.
//!
//! No other crate touches OS clock APIs; everything consumes [`TimeBase`].
//! Contract: `../lunalux-meta/interfaces/timebase-trait.md` (Status: DRAFT —
//! this crate is its reference). Goal doc:
//! `../lunalux-meta/goals/lunalux-timebase.md`. See ADR 0006 for the
//! PTP/IPMX strategy this design serves.

use std::time::{Duration, Instant};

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
}

/// Backend (a): the free-running system monotonic clock.
///
/// Epoch is process-start. Quality honestly reports `FreeRunning` — this is
/// the M0/M1 backend and the permanent fallback on every platform.
pub struct SystemTimeBase {
    origin: Instant,
}

impl SystemTimeBase {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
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
        MediaTime(self.origin.elapsed().as_nanos() as i64)
    }

    fn quality(&self) -> ClockQuality {
        ClockQuality {
            state: ClockState::FreeRunning,
            est_error: None,
            source: "system-monotonic".to_string(),
        }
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
}
