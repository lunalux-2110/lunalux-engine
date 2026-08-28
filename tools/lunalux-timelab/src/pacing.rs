//! The absolute-deadline pacing loop, shared by every experiment that asks
//! "did this thread wake up when it meant to?".
//!
//! The schedule, exactly:
//!
//! ```text
//!   deadline = now + interval
//!   loop {
//!       wait_until(deadline)
//!       actual = now()
//!       record(actual - deadline)          <- "error"
//!       deadline += interval
//!       if deadline <= actual {            <- could not keep up
//!           reanchors += 1
//!           deadline = actual + interval
//!       }
//!   }
//! ```
//!
//! Absolute deadlines, not repeated relative sleeps, because that is what a
//! paced sender does: a relative sleep accumulates every wakeup's overshoot
//! into permanent lateness. The re-anchor keeps `error` a measure of *one
//! wait's* precision even when the method cannot sustain the rate; how
//! often it fires (`reanchors`) is the separate, blunter answer to "can
//! this method hold the cadence at all", and `achieved_interval` says what
//! rate it managed instead.
//!
//! CPU consumption is reported alongside, because "holds a 3.7 us cadence"
//! and "holds a 3.7 us cadence while burning a whole core" are different
//! engineering answers — and because a thread under a Mach time-constraint
//! reservation is judged by the kernel on exactly that number
//! (`cpu_ns` / periods elapsed, against the declared computation budget).
//!
//! [`pace`] runs on the *calling* thread and touches no scheduling
//! attributes: whoever spawns the thread decides what priority or
//! reservation it carries, then calls this.
//!
//! macOS APIs consulted: `nanosleep(2)`, `mach_wait_until(2)` (the only
//! absolute-deadline wait on this platform), `clock_gettime(2)` with
//! `CLOCK_THREAD_CPUTIME_ID`. `std::thread::sleep` is included because it
//! is what engine code would reach for by default.

use std::hint::black_box;
use std::thread;
use std::time::Duration;

use crate::stats::Summary;
use crate::sys::clock::{mach_now, MachTimebase};
use crate::sys::ffi;

/// How a thread waits for its next deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `std::thread::sleep` with the remaining duration.
    ThreadSleep,
    /// `nanosleep(2)` with the remaining duration.
    Nanosleep,
    /// `mach_wait_until(2)` with the deadline itself — no relative
    /// conversion, no rounding.
    MachWaitUntil,
    /// `mach_wait_until` until `deadline - spin_margin`, then busy-wait on
    /// `mach_absolute_time`. Degenerates to a pure spin when the interval
    /// is shorter than the margin.
    SpinHybrid,
    /// Pure busy-wait. Not a shippable strategy at scale — it is the floor
    /// every other method is measured against.
    Spin,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Method::ThreadSleep => "thread-sleep",
            Method::Nanosleep => "nanosleep",
            Method::MachWaitUntil => "mach-wait-until",
            Method::SpinHybrid => "spin-hybrid",
            Method::Spin => "spin",
        }
    }

    /// Blocks until `deadline` (mach ticks), by this method. Returns
    /// whether this wakeup was *spoiled*: for [`Method::SpinHybrid`], the
    /// wait phase alone already reached or passed `deadline`, so the spin
    /// phase that was supposed to burn `spin_margin_ticks` of measurable
    /// CPU never ran at all. Every other method has no spin phase to lose
    /// and is never spoiled.
    #[inline]
    fn wait_until(self, deadline: u64, spin_margin_ticks: u64, tb: &MachTimebase) -> bool {
        match self {
            Method::ThreadSleep => {
                if let Some(rem) = remaining_ns(deadline, tb) {
                    thread::sleep(Duration::from_nanos(rem));
                }
                false
            }
            Method::Nanosleep => {
                if let Some(rem) = remaining_ns(deadline, tb) {
                    let req = libc::timespec {
                        tv_sec: (rem / 1_000_000_000) as libc::time_t,
                        tv_nsec: (rem % 1_000_000_000) as libc::c_long,
                    };
                    // SAFETY: `nanosleep` reads one `timespec` through the
                    // pointer and writes nothing (null remainder pointer).
                    unsafe { libc::nanosleep(&req, std::ptr::null_mut()) };
                }
                false
            }
            Method::MachWaitUntil => {
                if mach_now() < deadline {
                    // SAFETY: scalar argument, no pointers. A deadline in
                    // the past returns immediately.
                    unsafe { ffi::mach_wait_until(deadline) };
                }
                false
            }
            Method::SpinHybrid => {
                let wake = deadline.saturating_sub(spin_margin_ticks);
                if mach_now() < wake {
                    // SAFETY: as above.
                    unsafe { ffi::mach_wait_until(wake) };
                }
                // If the wait alone already reached `deadline`, the spin
                // loop below executes zero iterations: this period never
                // had a spin phase to measure, and its ~0 CPU is not an
                // honest budget-use sample.
                let spoiled = mach_now() >= deadline;
                spin_until(deadline);
                spoiled
            }
            Method::Spin => {
                spin_until(deadline);
                false
            }
        }
    }
}

/// Nanoseconds left until `deadline`, or `None` if it has already passed.
#[inline]
fn remaining_ns(deadline: u64, tb: &MachTimebase) -> Option<u64> {
    let now = mach_now();
    if deadline <= now {
        None
    } else {
        Some(tb.ticks_to_ns(deadline - now))
    }
}

#[inline]
fn spin_until(deadline: u64) {
    while black_box(mach_now()) < deadline {
        std::hint::spin_loop();
    }
}

/// What one paced run measured.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `actual - deadline` per wakeup, nanoseconds. Negative means early.
    pub error_ns: Summary,
    /// `actual[i] - actual[i-1]`, nanoseconds — the rate actually achieved.
    pub achieved_interval_ns: Summary,
    /// Wakeups where the next deadline had already passed on arrival, i.e.
    /// the method could not sustain this rate.
    pub reanchors: usize,
    /// Fraction of wakeups later than the deadline at all.
    pub late_fraction: f64,
    /// Thread CPU time divided by wall time over the recorded window.
    pub cpu_fraction: f64,
    /// Thread CPU time consumed over the recorded window.
    pub cpu_ns: f64,
    pub wall_ns: f64,
    /// Recorded periods whose wakeup already reached or passed its own
    /// deadline before a spin phase could run — see [`Method::wait_until`].
    /// These periods contributed ~0 CPU by construction, not an honest
    /// zero of budget use, so an aggregate over "CPU per period" must
    /// exclude them rather than average them in; see
    /// [`Outcome::honest_cpu_ns_per_period`].
    pub spoiled_periods: usize,
}

impl Outcome {
    /// True when the thread held the requested rate without ever falling
    /// behind — the headline pass/fail for a cadence.
    pub fn sustained(&self) -> bool {
        self.reanchors == 0
    }

    /// Total recorded periods (warmup excluded), spoiled or not.
    pub fn periods(&self) -> usize {
        self.error_ns.n
    }

    /// Recorded periods that were *not* spoiled — the ones with an actual
    /// spin phase to measure.
    pub fn honest_periods(&self) -> usize {
        self.periods().saturating_sub(self.spoiled_periods)
    }

    /// Fraction of recorded periods that were spoiled. `NaN` when the run
    /// recorded no periods at all.
    pub fn spoiled_fraction(&self) -> f64 {
        if self.periods() == 0 {
            f64::NAN
        } else {
            self.spoiled_periods as f64 / self.periods() as f64
        }
    }

    /// Mean CPU time consumed per period, counting only periods that had a
    /// spin phase to measure. Spoiled periods contribute ~0 CPU by
    /// construction (their spin never ran), so excluding them from the
    /// denominator — rather than averaging them in as honest zeros —
    /// recovers what the honest periods actually spent. `None` when every
    /// recorded period was spoiled, i.e. there is nothing honest to
    /// average.
    pub fn honest_cpu_ns_per_period(&self) -> Option<f64> {
        let honest = self.honest_periods();
        if honest == 0 {
            None
        } else {
            Some(self.cpu_ns / honest as f64)
        }
    }
}

/// Paces the calling thread to `interval_ns` for `samples` recorded
/// wakeups, after `warmup` discarded ones.
///
/// The caller owns the thread's scheduling treatment: this function sets
/// nothing, so the numbers describe whatever priority or reservation is
/// already in force.
pub fn pace(
    method: Method,
    interval_ns: u64,
    spin_margin_ns: u64,
    warmup: usize,
    samples: usize,
) -> Outcome {
    let tb = MachTimebase::get();
    let interval_ticks = tb.ns_to_ticks(interval_ns).max(1);
    let spin_margin_ticks = tb.ns_to_ticks(spin_margin_ns);

    let mut errors: Vec<f64> = Vec::with_capacity(samples);
    let mut achieved: Vec<f64> = Vec::with_capacity(samples);
    let mut reanchors = 0usize;
    let mut spoiled_periods = 0usize;

    let mut deadline = mach_now() + interval_ticks;
    let mut prev_wake: Option<u64> = None;
    let mut cpu_start = 0u64;
    let mut wall_start = 0u64;

    for i in 0..(warmup + samples) {
        if i == warmup {
            cpu_start = ffi::thread_cpu_time_ns();
            wall_start = mach_now();
        }
        let spoiled = method.wait_until(deadline, spin_margin_ticks, &tb);
        let actual = mach_now();

        if i >= warmup {
            errors.push(signed_ticks_to_ns(actual, deadline, &tb));
            if let Some(prev) = prev_wake {
                achieved.push(tb.ticks_to_ns(actual.saturating_sub(prev)) as f64);
            }
            if spoiled {
                spoiled_periods += 1;
            }
        }
        prev_wake = Some(actual);

        deadline += interval_ticks;
        if deadline <= actual {
            if i >= warmup {
                reanchors += 1;
            }
            deadline = actual + interval_ticks;
        }
    }

    let wall_ns = tb.ticks_to_ns(mach_now().saturating_sub(wall_start)) as f64;
    let cpu_ns = ffi::thread_cpu_time_ns().saturating_sub(cpu_start) as f64;
    let late_fraction = crate::stats::fraction_above(&errors, 0.0);

    Outcome {
        error_ns: Summary::of(&mut errors).expect("every run records at least one wakeup"),
        achieved_interval_ns: Summary::of(&mut achieved)
            .expect("every run records at least two wakeups"),
        reanchors,
        late_fraction,
        cpu_fraction: if wall_ns > 0.0 {
            cpu_ns / wall_ns
        } else {
            f64::NAN
        },
        cpu_ns,
        wall_ns,
        spoiled_periods,
    }
}

/// Samples that fit in `max_run_secs` at `interval_ns`, never more than
/// `samples` and never fewer than 100 — so a 1 ms interval does not turn a
/// run into a coffee break, and a pathological interval still produces
/// data.
pub fn samples_for(samples: usize, max_run_secs: f64, interval_ns: u64) -> usize {
    let cap = (max_run_secs * 1e9 / interval_ns.max(1) as f64) as usize;
    samples.min(cap.max(100))
}

/// `actual - deadline` in nanoseconds, keeping the sign that unsigned tick
/// counters would otherwise destroy.
fn signed_ticks_to_ns(actual: u64, deadline: u64, tb: &MachTimebase) -> f64 {
    if actual >= deadline {
        tb.ticks_to_ns(actual - deadline) as f64
    } else {
        -(tb.ticks_to_ns(deadline - actual) as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_error_keeps_its_sign() {
        let tb = MachTimebase { numer: 1, denom: 1 };
        assert_eq!(signed_ticks_to_ns(1_500, 1_000, &tb), 500.0);
        assert_eq!(signed_ticks_to_ns(1_000, 1_500, &tb), -500.0);
        assert_eq!(signed_ticks_to_ns(1_000, 1_000, &tb), 0.0);
    }

    #[test]
    fn sample_count_is_capped_by_run_time() {
        // 2 s at 1 ms is 2000 wakeups, not the million requested.
        assert_eq!(samples_for(1_000_000, 2.0, 1_000_000), 2_000);
        // Short intervals are limited by the sample count, not by time.
        assert_eq!(samples_for(1_000_000, 2.0, 1_000), 1_000_000);
        // The floor keeps a pathological interval from producing no data.
        assert_eq!(samples_for(1_000_000, 2.0, u64::MAX), 100);
    }

    #[test]
    #[ignore = "asserts a live busy-spin's measured CPU-per-period falls \
                within a 50-150% band; scheduler preemption on a \
                loaded/virtualized host can push the measured wall/CPU \
                ratio outside it"]
    fn cpu_per_period_scales_the_duty_cycle() {
        let outcome = pace(Method::Spin, 100_000, 0, 10, 200);
        // A pure spin burns the whole period, whatever the period is, and
        // `Method::Spin` never spoils a period (it has no wait phase to
        // overshoot), so every recorded period is honest.
        assert_eq!(outcome.spoiled_periods, 0);
        let per_period = outcome
            .honest_cpu_ns_per_period()
            .expect("a pure spin never spoils every period");
        assert!(
            (50_000.0..150_000.0).contains(&per_period),
            "cpu per period {per_period}"
        );
    }
}
