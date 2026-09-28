//! A sender's view of its timebase that a clock step cannot strand.
//!
//! A sender schedules every frame and every packet on its timebase, and a
//! timebase can jump: the host's PTP clock reads the raw host clock until
//! its first lock and grandmaster time after it — measured on the bench
//! as ~3.0e15 ns becoming ~1.1e14, a month *backwards* — and a follower
//! steps again whenever its offset outgrows the servo. A sender anchored
//! before the jump then waits for a deadline on a timeline the clock has
//! left (N-15: 1.17 Gb/s, then 0, the process alive), or, stepped forward,
//! owes a month of audio it would try to catch up at line rate.
//!
//! [`SteadyClock`] is the timebase with its steps taken out. It watches
//! the timebase's offset from the raw host clock — which never steps, and
//! which PTP only *slews* against between steps — and folds any jump in
//! that offset into a correction, so what it reports runs straight on
//! through the step. The frame grid, the audio grid and every departure
//! already queued stay where they were in real time, and the sender simply
//! keeps its cadence.
//!
//! That is the whole schedule's re-anchoring. What it does *not* do is
//! pretend the step did not happen to a session whose RTP timestamps are
//! the reference clock's own time (`mediaclk:direct=0` with
//! `ts-refclk:ptp`): that session reads [`SteadyClock::correction_ns`] and
//! re-derives its RTP offsets from the new clock, which is the timeline a
//! receiver on the same grandmaster expects.
//!
//! **One per thread.** The sender thread and its TX thread each get their
//! own, over the same inner timebase. Both see the same jump in the same
//! offset, so their corrections agree to within the slew between their
//! two readings (nanoseconds) — and neither has to wait for the other to
//! notice, which a shared correction would need a lock to promise.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use lunalux_timebase::{ClockQuality, MediaTime, TimeBase};

/// How far the timebase's offset from the raw clock must move between two
/// readings to count as a step rather than a slew.
///
/// A servo slewing at 500 ppm moves the offset 1 µs across a 2 ms loop
/// iteration and 50 µs across the longest backpressure wait a sender
/// takes, so a millisecond is far outside anything slewing produces. A
/// smaller step goes unnoticed and costs one slot's timing, once.
pub(crate) const STEP_THRESHOLD_NS: i64 = 1_000_000;

/// The widest bracket of raw readings an offset is measured inside.
///
/// A thread preempted between reading the media clock and the raw clock
/// would measure an offset out by however long it was away — and a
/// preemption over [`STEP_THRESHOLD_NS`] would read as a step that never
/// happened, shifting a PTP-referenced session's RTP timeline by that
/// much. So the media reading is bracketed by two raw ones, and a reading
/// whose bracket is wider than this is not judged at all.
const TRUST_WINDOW_NS: u64 = 100_000;

/// No reading yet.
const UNSET: i64 = i64::MIN;

/// A timebase whose steps are absorbed rather than passed on. See the
/// module docs.
pub(crate) struct SteadyClock {
    inner: Arc<dyn TimeBase>,
    /// The inner timebase's `now - raw` at the last reading.
    last_offset: AtomicI64,
    /// Every step absorbed so far, summed: `inner.now() - self.now()`.
    correction: AtomicI64,
    steps: AtomicU64,
}

impl SteadyClock {
    pub(crate) fn new(inner: Arc<dyn TimeBase>) -> SteadyClock {
        SteadyClock {
            inner,
            last_offset: AtomicI64::new(UNSET),
            correction: AtomicI64::new(0),
            steps: AtomicU64::new(0),
        }
    }

    /// How far the inner timebase is ahead of this one: add it to a
    /// reading of this clock to get the inner clock's time for the same
    /// instant.
    pub(crate) fn correction_ns(&self) -> i64 {
        self.correction.load(Ordering::Relaxed)
    }

    /// How many steps this clock has absorbed.
    pub(crate) fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }
}

impl TimeBase for SteadyClock {
    /// The inner timebase's cost, two raw reads and a few relaxed
    /// atomics. A backend with no raw clock (a test mock) has nothing to
    /// measure a step against and passes straight through.
    fn now(&self) -> MediaTime {
        let Some(before) = self.inner.raw_clock_ns() else {
            return self.inner.now();
        };
        let media = self.inner.now();
        let after = self.inner.raw_clock_ns().unwrap_or(before);
        let mut correction = self.correction.load(Ordering::Relaxed);
        let window = after.saturating_sub(before);
        if window > TRUST_WINDOW_NS {
            return MediaTime(media.0.saturating_sub(correction));
        }
        let raw = before.saturating_add(window / 2).min(i64::MAX as u64) as i64;
        let offset = media.0.saturating_sub(raw);
        let last = self.last_offset.swap(offset, Ordering::Relaxed);
        if last != UNSET {
            let jump = offset.saturating_sub(last);
            if jump.saturating_abs() > STEP_THRESHOLD_NS {
                correction = correction.saturating_add(jump);
                self.correction.store(correction, Ordering::Relaxed);
                self.steps.fetch_add(1, Ordering::Relaxed);
            }
        }
        MediaTime(media.0.saturating_sub(correction))
    }

    fn quality(&self) -> ClockQuality {
        self.inner.quality()
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        self.inner.raw_clock_ns()
    }

    fn wallclock_ns(&self) -> Option<u64> {
        self.inner.wallclock_ns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::SystemTimeBase;

    /// The host clock plus an offset a test can move: the shape of the
    /// host PTP clock at its first lock.
    struct Steppable {
        host: SystemTimeBase,
        offset: AtomicI64,
    }

    impl Steppable {
        fn new() -> Arc<Steppable> {
            Arc::new(Steppable {
                host: SystemTimeBase::new(),
                offset: AtomicI64::new(0),
            })
        }

        fn step(&self, ns: i64) {
            self.offset.fetch_add(ns, Ordering::Relaxed);
        }
    }

    impl TimeBase for Steppable {
        fn now(&self) -> MediaTime {
            MediaTime(self.host.now().0 + self.offset.load(Ordering::Relaxed))
        }
        fn quality(&self) -> ClockQuality {
            ClockQuality::free_running("test")
        }
        fn raw_clock_ns(&self) -> Option<u64> {
            self.host.raw_clock_ns()
        }
    }

    #[test]
    fn a_step_either_way_is_absorbed_and_counted() {
        let inner = Steppable::new();
        let steady = SteadyClock::new(inner.clone());
        let before = steady.now();
        inner.step(-2_900_000_000_000_000);
        let after = steady.now();
        assert!(
            after >= before,
            "stepped back a month, read {after:?} after {before:?}"
        );
        assert!(
            after.0 - before.0 < 50_000_000,
            "and ran on from where it was"
        );
        // To within the bracket an offset is measured inside.
        let near = |got: i64, want: i64| (got - want).abs() <= TRUST_WINDOW_NS as i64;
        assert!(near(steady.correction_ns(), -2_900_000_000_000_000));

        inner.step(5_000_000_000);
        let later = steady.now();
        assert!(later >= after && later.0 - after.0 < 50_000_000);
        assert_eq!(steady.steps(), 2);
        assert!(near(
            steady.correction_ns(),
            -2_900_000_000_000_000 + 5_000_000_000
        ));
        let behind = inner.now().0 - (later.0 + steady.correction_ns());
        assert!((0..50_000_000).contains(&behind), "{behind} ns");
    }

    #[test]
    fn a_slew_is_not_a_step() {
        let inner = Steppable::new();
        let steady = SteadyClock::new(inner.clone());
        steady.now();
        for _ in 0..100 {
            inner.step(STEP_THRESHOLD_NS / 10);
            steady.now();
        }
        assert_eq!(steady.steps(), 0);
        assert_eq!(steady.correction_ns(), 0);
    }

    /// A clock whose next reading is taken 2 ms late — a thread
    /// preempted between its media and raw reads.
    struct Stalling {
        host: SystemTimeBase,
        stall: std::sync::atomic::AtomicBool,
    }

    impl TimeBase for Stalling {
        fn now(&self) -> MediaTime {
            let at = self.host.now();
            if self.stall.swap(false, Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            at
        }
        fn quality(&self) -> ClockQuality {
            ClockQuality::free_running("test")
        }
        fn raw_clock_ns(&self) -> Option<u64> {
            self.host.raw_clock_ns()
        }
    }

    #[test]
    fn a_preempted_reading_is_not_a_step() {
        let inner = Arc::new(Stalling {
            host: SystemTimeBase::new(),
            stall: std::sync::atomic::AtomicBool::new(false),
        });
        let steady = SteadyClock::new(inner.clone());
        steady.now();
        inner.stall.store(true, Ordering::Relaxed);
        steady.now();
        steady.now();
        assert_eq!(steady.steps(), 0, "a 2 ms stall was taken for a step");
        assert_eq!(steady.correction_ns(), 0);
    }

    #[test]
    fn two_clocks_over_one_timebase_agree_after_a_step() {
        let inner = Steppable::new();
        let a = SteadyClock::new(inner.clone());
        let b = SteadyClock::new(inner.clone());
        a.now();
        b.now();
        inner.step(-1_000_000_000_000);
        let (ra, rb) = (a.now(), b.now());
        assert!((ra.0 - rb.0).abs() < 1_000_000, "{ra:?} vs {rb:?}");
    }
}
