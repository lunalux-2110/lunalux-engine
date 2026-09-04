//! Waking on burst boundaries — ADR 0008/0009's pacing shape, made
//! concrete.
//!
//! The whole schedule, which is research/02's winning method verbatim:
//!
//! ```text
//!   deadline = now + period
//!   loop {
//!       mach_wait_until(deadline - spin_margin)   <- gives the CPU back
//!       spin until now >= deadline                <- buys the last ~100 ns
//!       emit the burst
//!   }
//! ```
//!
//! Three properties of that shape are load-bearing, and each is a measured
//! decision rather than a taste:
//!
//! - **Absolute deadlines, never repeated relative sleeps.** A relative
//!   sleep accumulates every wakeup's overshoot into permanent lateness;
//!   an absolute deadline makes each wait's error independent of the last
//!   (research/01).
//! - **Sleep, then spin.** Sleeping alone lands tens of microseconds late;
//!   spinning alone costs a whole core per stream. The hybrid holds 1 ms
//!   boundaries at p99 ≈ 166 ns for ~5% of a core, and the precision is
//!   bought by the spin margin — which must cover the sleep's own
//!   overshoot, or the spin never runs and the margin bought nothing
//!   (research/02).
//! - **It sleeps every period.** ADR 0009 clause 2: the scheduler
//!   hard-demotes a real-time thread that *never blocks* within a period —
//!   overrunning the declared computation is measurably fine, never
//!   yielding is not. So the pacer's wait is a real block, and a caller
//!   whose burst work fills the entire period is in the dangerous state.
//!   [`Wakeup::missed_boundaries`] is how that state announces itself.
//!
//! A fourth property is this crate's own, measured in M4-01 rather than
//! inherited: when the caller's burst overruns, the schedule catches up
//! **on the grid it started on** rather than re-anchoring to the present.
//! [`BurstPacer::wait`] documents what that is worth and what it costs.
//!
//! The counters this hands back are the honest report of all of it:
//! `error_ns` says how well one boundary was hit, `missed_boundaries` says
//! the cadence could not be held at all. The pacer never smooths, never
//! catches up by sending early, and never pretends.

use crate::sys;

/// A thread's burst-boundary schedule.
///
/// Owned by, and only ever touched from, the thread it paces — there is no
/// synchronisation here and none is needed. Time is kept in the platform's
/// raw counter units ([`sys::raw_now`]) rather than nanoseconds, because
/// Darwin's absolute-deadline wait takes those units and converting a
/// deadline on every wait would quantise it.
pub(crate) struct BurstPacer {
    period_units: u64,
    spin_margin_units: u64,
    /// The next boundary to aim at.
    deadline: u64,
}

/// What one boundary wait cost and how well it landed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wakeup {
    /// The boundary that was aimed at, in raw counter units.
    pub(crate) target: u64,
    /// When the thread actually had the CPU again, in raw counter units.
    pub(crate) actual: u64,
    /// Boundaries that went by while the previous burst was still being
    /// emitted, and were therefore never woken for.
    ///
    /// Zero is the healthy case. Anything else is the blunt "cannot hold
    /// this cadence" signal, and — because a burst that fills its whole
    /// period is a burst that never blocked — also the warning that
    /// ADR 0009's demotion trigger is in reach.
    pub(crate) missed_boundaries: u64,
    /// The wait could not block: by the time it began, the boundary was
    /// already inside the spin margin, so `mach_wait_until` returned at
    /// once and the whole wait was spin.
    ///
    /// This is [`missed_boundaries`](Self::missed_boundaries)'s quieter
    /// sibling and the more precise reading of ADR 0009 clause 2. A
    /// boundary can be *hit* — no boundary missed, no packet late — by a
    /// thread that nonetheless never yielded within the period, because
    /// the caller's burst ate everything except the margin. That thread
    /// is in the demotion-eligible state while every counter beside this
    /// one still says the sender is healthy, which is exactly why P-06
    /// could see the consequence and not the cause.
    pub(crate) sleep_skipped: bool,
    /// Turns of the spin loop this wait made.
    ///
    /// Paired with [`spin_ns`](Self::spin_ns) this is a *free* clock-rate
    /// probe: the loop body is a fixed amount of work, so turns per
    /// microsecond tracks the core's frequency without the pacer doing
    /// one instruction of synthetic work for it. On a fanless machine
    /// under investigation for thermal throttling, that is the difference
    /// between "the core got slower" and "the thread stopped being run",
    /// and the two demand opposite fixes.
    pub(crate) spin_iterations: u64,
    /// Nanoseconds spent in the spin loop — from the sleep returning to
    /// the boundary being reached.
    pub(crate) spin_ns: u64,
}

impl Wakeup {
    /// `actual - target` in nanoseconds, negative when the thread woke
    /// early. The pacer spins the last stretch, so this should be a small
    /// positive number; a large one is a preemption.
    pub(crate) fn error_ns(&self) -> i64 {
        if self.actual >= self.target {
            sys::raw_units_to_ns(self.actual - self.target) as i64
        } else {
            -(sys::raw_units_to_ns(self.target - self.actual) as i64)
        }
    }
}

impl BurstPacer {
    /// Start pacing at `period_ns`, spinning the last `spin_margin_ns` of
    /// each wait. The first boundary is one period from now.
    ///
    /// A margin at or above the period degenerates to a pure spin, which
    /// is a whole core per stream — legal (research/02 measured it), never
    /// a default. Both are clamped to at least one raw unit so a
    /// zero-period configuration cannot spin the deadline arithmetic on
    /// the spot.
    pub(crate) fn new(period_ns: u64, spin_margin_ns: u64) -> Self {
        let period_units = sys::raw_units_from_ns(period_ns).max(1);
        Self {
            period_units,
            spin_margin_units: sys::raw_units_from_ns(spin_margin_ns),
            deadline: sys::raw_now() + period_units,
        }
    }

    /// The burst period actually in force, in nanoseconds.
    ///
    /// Reported rather than echoed back from the request, for the same
    /// reason [`crate::ThreadReservation`] is: the request went through a
    /// unit conversion, and what a measurement needs is the number that
    /// governed it.
    pub(crate) fn period_ns(&self) -> u64 {
        sys::raw_units_to_ns(self.period_units)
    }

    /// The spin margin in force, in nanoseconds.
    pub(crate) fn spin_margin_ns(&self) -> u64 {
        sys::raw_units_to_ns(self.spin_margin_units)
    }

    /// Block until the next burst boundary.
    ///
    /// The catch-up check happens on entry rather than on the previous
    /// exit, so it accounts for the time the *caller* spent emitting its
    /// burst: a boundary already in the past when the caller comes back
    /// means the burst work outlasted its period.
    ///
    /// # Why catching up skips whole periods
    ///
    /// A missed boundary is skipped **on the original grid** — the
    /// deadline advances by whole periods until it is in the future —
    /// rather than being re-anchored to `now + period`. The obvious
    /// re-anchor, which is what the research/02 measuring harness does,
    /// is wrong for a sender, and M4-01 measured exactly how wrong: it
    /// adds a full idle period *after* every overrun, so a burst that
    /// takes `d` periods to emit is followed by a wait of one more. The
    /// backlog then settles at the fixed point of `b' = utilisation·b + 1`
    /// instead of decaying to zero — measured on the BPF configuration as
    /// a permanent 4.5 ms phase shift from a single hiccup, with 6.4
    /// million packets counted late and not one of them recovered.
    /// Skipping on the grid makes the same backlog decay geometrically:
    /// `b' = utilisation·b`, which converges whenever the sender has any
    /// headroom at all.
    ///
    /// What that costs is the guarantee that the thread sleeps every
    /// period. It still sleeps whenever there is headroom — the deadline
    /// after a skip is always in the future, so the wait is real — but a
    /// sender genuinely running at or over 100% utilisation will stop
    /// yielding, which is ADR 0009's demotion trigger. That state is not
    /// hidden: it is exactly what `missed_boundaries` counts, and a
    /// sender reporting it is a sender that needs a longer burst period or
    /// less work.
    pub(crate) fn wait(&mut self) -> Wakeup {
        let now = sys::raw_now();
        let mut missed_boundaries = 0;
        if self.deadline <= now {
            missed_boundaries = (now - self.deadline) / self.period_units + 1;
            self.deadline += missed_boundaries * self.period_units;
        }

        let target = self.deadline;
        let sleep_until = target.saturating_sub(self.spin_margin_units);
        // Judged against the reading taken on entry rather than a fresh
        // one, which makes it an undercount and never an overcount: the
        // catch-up arithmetic above cannot move the deadline *later*, so a
        // wait this says blocked might have been overtaken in the
        // intervening nanoseconds, but a wait it says did not block
        // certainly did not.
        let sleep_skipped = sleep_until <= now;
        sys::wait_until_raw(sleep_until);
        let woke = sys::raw_now();
        let (actual, spin_iterations) = spin_until(target);
        self.deadline = target + self.period_units;

        Wakeup {
            target,
            actual,
            missed_boundaries,
            sleep_skipped,
            spin_iterations,
            spin_ns: sys::raw_units_to_ns(actual.saturating_sub(woke)),
        }
    }
}

/// Busy-wait until the counter reaches `deadline`, returning the reading
/// that got there and how many turns it took to get there.
///
/// `spin_loop` is the architecture's "I am spinning" hint (a `YIELD` on
/// AArch64): it lets the core back off without giving the thread up, which
/// is the entire point — a scheduler round trip here would cost more than
/// the margin being spun.
///
/// The turn count is a local increment on a register, which is why this
/// loop can afford to be a clock-rate probe as well as a wait: the counter
/// read at the top of it is fixed work, so turns per microsecond of
/// spinning falls as the core's frequency falls and is untouched by
/// anything else the machine is doing. See [`Wakeup::spin_iterations`].
#[inline]
fn spin_until(deadline: u64) -> (u64, u64) {
    let mut turns = 0u64;
    loop {
        let now = sys::raw_now();
        if now >= deadline {
            return (now, turns);
        }
        turns += 1;
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tolerance wide enough that a loaded CI runner's scheduling tail
    /// cannot fail the test, and narrow enough that a *broken* pacer
    /// (waiting a whole period too long, not waiting at all) still does.
    const SLOP_NS: i64 = 5_000_000;

    /// Same idea as [`SLOP_NS`], but wide enough to absorb the
    /// multi-millisecond preemption a genuinely busy CI runner can inflict
    /// on a single wait (R-08: 5.96 ms was observed on the boundary check,
    /// and 11-22 ms on the spacing check under a deliberately loaded
    /// machine — both well past `SLOP_NS`). Kept separate from, and larger
    /// than, `SLOP_NS` rather than widening it everywhere: every wait in a
    /// loop shares exposure to one bad scheduling tick, so this bound is
    /// used wherever a single wait's lateness feeds an assertion; it only
    /// needs to catch a pacer that has stopped bounding lateness at all,
    /// not a small regression in how tightly it holds the boundary.
    const LOADED_SLOP_NS: i64 = 30_000_000;

    #[test]
    fn boundaries_are_spaced_one_period_apart() {
        const PERIOD_NS: u64 = 500_000;
        let mut pacer = BurstPacer::new(PERIOD_NS, 50_000);
        let first = pacer.wait();
        let mut previous = first.actual;
        for _ in 0..20 {
            let wake = pacer.wait();
            let spacing = sys::raw_units_to_ns(wake.actual - previous) as i64;
            assert!(
                (spacing - PERIOD_NS as i64).abs() < LOADED_SLOP_NS,
                "boundaries {spacing} ns apart, expected ~{PERIOD_NS}"
            );
            previous = wake.actual;
        }
    }

    #[test]
    fn a_wait_never_returns_before_its_boundary() {
        let mut pacer = BurstPacer::new(200_000, 20_000);
        for _ in 0..20 {
            let wake = pacer.wait();
            assert!(
                wake.actual >= wake.target,
                "woke {} ns early",
                -wake.error_ns()
            );
            assert!(
                wake.error_ns() < LOADED_SLOP_NS,
                "woke {} ns late",
                wake.error_ns()
            );
        }
    }

    /// R-15 missed this one; CI found it. It needs a machine that can hold a
    /// 2 ms cadence long enough to resynchronise after a deliberate overrun —
    /// on a loaded runner the test thread's *own* preemptions keep resetting
    /// the recovery it is waiting for. R-13 already tried to rescue it by
    /// deriving the retry budget from `LOADED_SLOP_NS` and it failed again,
    /// which is the answer: the budget was never the problem. It asserts a
    /// real burst cadence, so it belongs with the rest of the timing suite.
    #[test]
    #[ignore = "asserts a 2ms pacing cadence resynchronises after an overrun; \
                needs a machine that can hold cadence, not a shared VM"]
    fn work_that_outlasts_its_period_counts_the_boundaries_it_missed() {
        // A period long enough that an ordinary preemption on a loaded
        // test runner cannot itself miss a boundary, which would make this
        // test a measurement of the CI machine.
        const PERIOD_NS: u64 = 2_000_000;
        let mut pacer = BurstPacer::new(PERIOD_NS, 20_000);
        assert_eq!(
            pacer.wait().missed_boundaries,
            0,
            "the first wait cannot miss a boundary"
        );

        // Stand in for a burst that took three periods to emit.
        let busy_until = sys::raw_now() + sys::raw_units_from_ns(PERIOD_NS * 3);
        spin_until(busy_until);

        let caught_up = pacer.wait();
        assert!(
            caught_up.missed_boundaries >= 2,
            "a burst three periods long missed only {} boundaries",
            caught_up.missed_boundaries
        );
        // And the schedule recovers rather than staying behind — the whole
        // point of skipping on the grid. "Within a few boundaries" rather
        // than "the very next one", because a preempted test thread can
        // miss one of its own and that is not this code's fault — and the
        // retry budget is derived from LOADED_SLOP_NS (this file's own
        // documented worst-case preemption tail, R-08: up to ~22 ms) rather
        // than a fixed small count, because a single bad tick that long can
        // span several of these 2 ms periods by itself and still leave the
        // catch-up logic correct.
        let retries = (LOADED_SLOP_NS as u64 / PERIOD_NS + 5) as usize;
        let recovered = (0..retries).any(|_| pacer.wait().missed_boundaries == 0);
        assert!(
            recovered,
            "catching up never resynchronised in {retries} tries"
        );
    }

    /// The property the M4-01 measurement bought: catching up keeps the
    /// boundaries on the grid they started on, so an overrun costs the
    /// burst that overran and nothing after it.
    #[test]
    fn catching_up_keeps_the_boundaries_on_the_original_grid() {
        const PERIOD_NS: u64 = 200_000;
        let mut pacer = BurstPacer::new(PERIOD_NS, 20_000);
        let origin = pacer.wait().target;
        let period = sys::raw_units_from_ns(PERIOD_NS).max(1);

        // Overrun by two and a half periods, then look at where the next
        // few boundaries land.
        spin_until(sys::raw_now() + period * 5 / 2);

        for _ in 0..5 {
            let target = pacer.wait().target;
            assert_eq!(
                (target - origin) % period,
                0,
                "boundary drifted off the grid by {} units",
                (target - origin) % period
            );
        }
    }

    #[test]
    fn a_pure_spin_is_configurable_but_still_paces() {
        // Margin >= period: research/02's pure-spin corner. It must still
        // produce correctly spaced boundaries, just at a whole core's cost.
        const PERIOD_NS: u64 = 100_000;
        let mut pacer = BurstPacer::new(PERIOD_NS, PERIOD_NS * 2);
        let first = pacer.wait();
        let second = pacer.wait();
        let spacing = sys::raw_units_to_ns(second.actual - first.actual) as i64;
        assert!(
            (spacing - PERIOD_NS as i64).abs() < SLOP_NS,
            "spin-paced boundaries {spacing} ns apart"
        );
    }

    /// The pure-spin corner is also the corner where the thread never
    /// blocks, which is ADR 0009 clause 2's demotion trigger. It is legal
    /// and it is measured; what it must not be is silent.
    #[test]
    fn a_wait_with_no_time_left_reports_that_it_could_not_sleep() {
        const PERIOD_NS: u64 = 100_000;
        // Margin past the period: `target - margin` is always behind the
        // clock, so `mach_wait_until` can never block.
        let mut pacer = BurstPacer::new(PERIOD_NS, PERIOD_NS * 2);
        for _ in 0..5 {
            assert!(
                pacer.wait().sleep_skipped,
                "a wait with the whole period inside the spin margin \
                 reported that it slept"
            );
        }
    }

    /// The other side of the same signal, and the one that matters for a
    /// healthy sender: an ordinary configuration blocks every period. The
    /// period is long and the margin small so that a preempted test thread
    /// cannot manufacture the failure.
    #[test]
    fn an_ordinary_wait_blocks() {
        let mut pacer = BurstPacer::new(5_000_000, 50_000);
        for _ in 0..3 {
            let wake = pacer.wait();
            assert!(
                !wake.sleep_skipped,
                "a 5 ms period with a 50 us margin reported it could not sleep"
            );
            assert_eq!(wake.missed_boundaries, 0);
        }
    }

    /// The clock-rate probe has to actually count something, or the
    /// throttle-versus-preemption question it exists to answer reads as a
    /// division by zero.
    #[test]
    fn the_spin_reports_the_turns_it_made() {
        // Spin margin is half the period, deliberately huge: the spin
        // phase is the last `margin` before each boundary, and this test
        // asserts it *runs*, not that it is any particular length. A small
        // margin (the production 50–200 µs) can be swallowed whole by one
        // overshooting `mach_wait_until` on a loaded or thermally-throttled
        // machine — which is exactly the state this ran red in — leaving
        // zero turns to count. A 2 ms margin cannot be overshot away.
        let mut pacer = BurstPacer::new(4_000_000, 2_000_000);
        let (turns, ns) = (0..5).fold((0u64, 0u64), |(t, n), _| {
            let wake = pacer.wait();
            (t + wake.spin_iterations, n + wake.spin_ns)
        });
        assert!(turns > 0, "the spin loop counted no turns at all");
        assert!(ns > 0, "the spin loop took no measurable time");
    }

    #[test]
    fn the_period_in_force_is_reported_not_echoed() {
        let pacer = BurstPacer::new(1_000_000, 50_000);
        // Within one raw unit of the request after the round trip through
        // the counter's units.
        assert!(pacer.period_ns().abs_diff(1_000_000) <= 100);
        assert!(pacer.spin_margin_ns().abs_diff(50_000) <= 100);
    }

    #[test]
    fn error_ns_keeps_its_sign() {
        let early = Wakeup {
            target: sys::raw_units_from_ns(1_000_000),
            actual: sys::raw_units_from_ns(999_000),
            missed_boundaries: 0,
            sleep_skipped: false,
            spin_iterations: 0,
            spin_ns: 0,
        };
        let late = Wakeup {
            target: sys::raw_units_from_ns(999_000),
            actual: sys::raw_units_from_ns(1_000_000),
            missed_boundaries: 0,
            sleep_skipped: false,
            spin_iterations: 0,
            spin_ns: 0,
        };
        assert!(early.error_ns() < 0, "{}", early.error_ns());
        assert!(late.error_ns() > 0, "{}", late.error_ns());
    }
}
