//! `timelab sleep` — can a userspace macOS thread hold a packet cadence?
//!
//! Each run paces a thread to an absolute deadline schedule and records
//! where it actually woke up. The schedule, exactly:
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
//! engineering answers.
//!
//! macOS APIs consulted: `nanosleep(2)`, `mach_wait_until(2)` (the only
//! absolute-deadline wait on this platform), `clock_gettime(2)` with
//! `CLOCK_THREAD_CPUTIME_ID`, plus the priority APIs documented in
//! [`crate::sys::priority`]. `std::thread::sleep` is included because it is
//! what engine code would reach for by default.

use std::hint::black_box;
use std::thread;
use std::time::Duration;

use crate::json::Json;
use crate::stats::{fmt_ns, Summary};
use crate::sys::clock::{mach_now, MachTimebase};
use crate::sys::ffi;
use crate::sys::priority::{self, PriorityKind, PriorityOutcome};

/// The 1080p59.94 packet cadence the brief names as the target to beat.
///
/// Recorded here as the *brief's* figure. For reference, this session's own
/// arithmetic for a 1080p59.94 2110-20 flow — 1920x1080 at 10-bit 4:2:2 is
/// 5,184,000 bytes/frame, ~1428-byte payloads gives ~3630 packets/frame, and
/// a 2110-21 gapped sender spreads them over 1080/1125 of the 16.68 ms frame
/// — lands nearer 4.4 us. The two are the same order of magnitude and the
/// conclusions do not turn on which is used; the brief's number is the
/// default so the findings doc matches the question that was asked.
pub const PACKET_CADENCE_NS: u64 = 3_704;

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

    /// Blocks until `deadline` (mach ticks), by this method.
    #[inline]
    fn wait_until(self, deadline: u64, spin_margin_ticks: u64, tb: &MachTimebase) {
        match self {
            Method::ThreadSleep => {
                if let Some(rem) = remaining_ns(deadline, tb) {
                    thread::sleep(Duration::from_nanos(rem));
                }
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
            }
            Method::MachWaitUntil => {
                if mach_now() < deadline {
                    // SAFETY: scalar argument, no pointers. A deadline in
                    // the past returns immediately.
                    unsafe { ffi::mach_wait_until(deadline) };
                }
            }
            Method::SpinHybrid => {
                let wake = deadline.saturating_sub(spin_margin_ticks);
                if mach_now() < wake {
                    // SAFETY: as above.
                    unsafe { ffi::mach_wait_until(wake) };
                }
                spin_until(deadline);
            }
            Method::Spin => spin_until(deadline),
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

/// Knobs for one `sleep` run.
#[derive(Debug, Clone)]
pub struct Config {
    pub intervals_ns: Vec<u64>,
    pub methods: Vec<Method>,
    pub priorities: Vec<PriorityKind>,
    /// Recorded wakeups per (method, interval, priority) combination.
    pub samples: usize,
    /// Wakeups run and discarded before recording starts.
    pub warmup: usize,
    /// Ceiling on one combination's wall time; `samples` is reduced to fit
    /// so a 1 ms interval does not turn the run into a coffee break.
    pub max_run_secs: f64,
    /// How early [`Method::SpinHybrid`] stops sleeping and starts spinning.
    pub spin_margin_ns: u64,
}

impl Config {
    /// Samples actually taken for `interval_ns`, after the time cap.
    pub fn samples_for(&self, interval_ns: u64) -> usize {
        let cap = (self.max_run_secs * 1e9 / interval_ns.max(1) as f64) as usize;
        self.samples.min(cap.max(100))
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            (
                "intervals_ns",
                Json::Arr(
                    self.intervals_ns
                        .iter()
                        .map(|v| Json::Int(*v as i64))
                        .collect(),
                ),
            ),
            (
                "methods",
                Json::Arr(self.methods.iter().map(|m| Json::str(m.name())).collect()),
            ),
            (
                "priorities",
                Json::Arr(
                    self.priorities
                        .iter()
                        .map(|p| Json::str(p.name()))
                        .collect(),
                ),
            ),
            ("samples", Json::Int(self.samples as i64)),
            ("warmup", Json::Int(self.warmup as i64)),
            ("max_run_secs", Json::num(self.max_run_secs)),
            ("spin_margin_ns", Json::Int(self.spin_margin_ns as i64)),
        ])
    }
}

/// One (method, interval, priority) combination.
#[derive(Debug, Clone)]
pub struct RunReport {
    pub method: Method,
    pub interval_ns: u64,
    pub priority: PriorityOutcome,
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
    pub wall_ns: f64,
}

impl RunReport {
    /// True when the thread held the requested rate without ever falling
    /// behind — the headline pass/fail for a cadence.
    pub fn sustained(&self) -> bool {
        self.reanchors == 0
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            ("method", Json::str(self.method.name())),
            ("interval_ns", Json::Int(self.interval_ns as i64)),
            ("priority", self.priority.to_json()),
            ("error_ns", self.error_ns.to_json()),
            ("achieved_interval_ns", self.achieved_interval_ns.to_json()),
            ("reanchors", Json::Int(self.reanchors as i64)),
            ("late_fraction", Json::num(self.late_fraction)),
            ("cpu_fraction", Json::num(self.cpu_fraction)),
            ("wall_ns", Json::num(self.wall_ns)),
            ("sustained", Json::Bool(self.sustained())),
        ])
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub runs: Vec<RunReport>,
    pub packet_cadence_ns: u64,
}

pub fn run(cfg: &Config) -> Report {
    let mut runs = Vec::new();
    for &interval in &cfg.intervals_ns {
        for &method in &cfg.methods {
            for &prio in &cfg.priorities {
                runs.push(run_one(cfg, method, interval, prio));
            }
        }
    }
    Report {
        runs,
        packet_cadence_ns: PACKET_CADENCE_NS,
    }
}

/// Runs one combination on its own thread.
///
/// A fresh thread per combination is not an optimization — priority is a
/// per-thread attribute, and neither a raised QoS class nor a
/// time-constraint reservation can be reliably undone, so reusing a thread
/// would leak one row's scheduling treatment into the next.
fn run_one(cfg: &Config, method: Method, interval_ns: u64, prio: PriorityKind) -> RunReport {
    let samples = cfg.samples_for(interval_ns);
    let warmup = cfg.warmup;
    let spin_margin_ns = cfg.spin_margin_ns;

    thread::spawn(move || {
        let tb = MachTimebase::get();
        let outcome = priority::apply(prio, interval_ns);
        let interval_ticks = tb.ns_to_ticks(interval_ns).max(1);
        let spin_margin_ticks = tb.ns_to_ticks(spin_margin_ns);

        let mut errors: Vec<f64> = Vec::with_capacity(samples);
        let mut achieved: Vec<f64> = Vec::with_capacity(samples);
        let mut reanchors = 0usize;

        let mut deadline = mach_now() + interval_ticks;
        let mut prev_wake: Option<u64> = None;
        let mut cpu_start = 0u64;
        let mut wall_start = 0u64;

        for i in 0..(warmup + samples) {
            if i == warmup {
                cpu_start = ffi::thread_cpu_time_ns();
                wall_start = mach_now();
            }
            method.wait_until(deadline, spin_margin_ticks, &tb);
            let actual = mach_now();

            if i >= warmup {
                errors.push(signed_ticks_to_ns(actual, deadline, &tb));
                if let Some(prev) = prev_wake {
                    achieved.push(tb.ticks_to_ns(actual.saturating_sub(prev)) as f64);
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

        RunReport {
            method,
            interval_ns,
            priority: outcome,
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
            wall_ns,
        }
    })
    .join()
    .expect("measurement thread does not panic")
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

pub fn render_text(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "wakeup error vs absolute deadline (negative = early)\n\
         packet cadence of interest: {}\n\n",
        fmt_ns(report.packet_cadence_ns as f64)
    ));

    let mut current_interval = None;
    for r in &report.runs {
        if current_interval != Some(r.interval_ns) {
            current_interval = Some(r.interval_ns);
            out.push_str(&format!(
                "\ninterval {} ({:.0} Hz)\n",
                fmt_ns(r.interval_ns as f64),
                1e9 / r.interval_ns as f64
            ));
        }
        out.push_str(&format!(
            "  {:<16} {:<20} {}\n",
            r.method.name(),
            r.priority.requested.name(),
            r.error_ns.render_ns()
        ));
        out.push_str(&format!(
            "  {:<16} {:<20} achieved={} reanchors={} late={:.3} cpu={:.3}\n",
            "",
            "",
            fmt_ns(r.achieved_interval_ns.p50),
            r.reanchors,
            r.late_fraction,
            r.cpu_fraction
        ));
        if !r.priority.applied {
            out.push_str(&format!(
                "  {:<16} {:<20} !! {}\n",
                "", "", r.priority.detail
            ));
        }
    }

    out.push_str("\nsustained cadences (never fell behind the deadline schedule)\n");
    let mut any = false;
    for r in &report.runs {
        if r.sustained() {
            any = true;
            out.push_str(&format!(
                "  {} @ {} / {}: p99 error {}, cpu {:.3}\n",
                r.method.name(),
                fmt_ns(r.interval_ns as f64),
                r.priority.requested.name(),
                fmt_ns(r.error_ns.p99),
                r.cpu_fraction
            ));
        }
    }
    if !any {
        out.push_str("  none\n");
    }
    out
}

pub fn to_json(report: &Report) -> Json {
    Json::obj([
        (
            "packet_cadence_ns",
            Json::Int(report.packet_cadence_ns as i64),
        ),
        (
            "runs",
            Json::Arr(report.runs.iter().map(RunReport::to_json).collect()),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick_config(method: Method, interval_ns: u64) -> Config {
        Config {
            intervals_ns: vec![interval_ns],
            methods: vec![method],
            priorities: vec![PriorityKind::Default],
            samples: 300,
            warmup: 20,
            max_run_secs: 1.0,
            spin_margin_ns: 100_000,
        }
    }

    #[test]
    fn sample_count_is_capped_by_run_time() {
        let cfg = Config {
            samples: 1_000_000,
            max_run_secs: 2.0,
            ..quick_config(Method::Spin, 1_000_000)
        };
        // 2 s at 1 ms is 2000 wakeups, not the million requested.
        assert_eq!(cfg.samples_for(1_000_000), 2_000);
        // Short intervals are limited by `samples`, not by time.
        assert_eq!(cfg.samples_for(1_000), 1_000_000);
        // The floor keeps a pathological interval from producing no data.
        assert_eq!(cfg.samples_for(u64::MAX), 100);
    }

    #[test]
    fn signed_error_keeps_its_sign() {
        let tb = MachTimebase { numer: 1, denom: 1 };
        assert_eq!(signed_ticks_to_ns(1_500, 1_000, &tb), 500.0);
        assert_eq!(signed_ticks_to_ns(1_000, 1_500, &tb), -500.0);
        assert_eq!(signed_ticks_to_ns(1_000, 1_000, &tb), 0.0);
    }

    #[test]
    fn spin_holds_a_short_cadence_precisely() {
        // The floor: a busy-wait on the hardware counter lands within a
        // microsecond of its deadline. Asserted at the median, not the
        // tail — `cargo test` runs this alongside other tests on a loaded
        // machine, and the preemptions that produces are the very thing
        // the real experiment is meant to measure, not a harness bug.
        let report = run(&quick_config(Method::Spin, 20_000));
        let r = &report.runs[0];
        assert!(r.error_ns.p50 < 1_000.0, "p50 error {}", r.error_ns.p50);
        assert!(
            r.cpu_fraction > 0.8,
            "spin should burn CPU: {}",
            r.cpu_fraction
        );
    }

    #[test]
    fn every_method_produces_a_populated_report() {
        let all = [
            Method::ThreadSleep,
            Method::Nanosleep,
            Method::MachWaitUntil,
            Method::SpinHybrid,
            Method::Spin,
        ];
        for method in all {
            let report = run(&quick_config(method, 1_000_000));
            let r = &report.runs[0];
            assert!(r.error_ns.n >= 100, "{}: n={}", method.name(), r.error_ns.n);
            assert!(r.wall_ns > 0.0);
            assert!(r.achieved_interval_ns.p50 > 0.0);
        }
    }

    #[test]
    fn sleeping_methods_do_not_burn_a_core() {
        let report = run(&quick_config(Method::MachWaitUntil, 1_000_000));
        assert!(report.runs[0].cpu_fraction < 0.5);
    }

    #[test]
    fn a_run_covers_the_full_method_priority_matrix() {
        let cfg = Config {
            intervals_ns: vec![500_000],
            methods: vec![Method::MachWaitUntil, Method::Spin],
            priorities: vec![PriorityKind::Default, PriorityKind::QosUserInteractive],
            samples: 200,
            warmup: 10,
            max_run_secs: 0.5,
            spin_margin_ns: 100_000,
        };
        let report = run(&cfg);
        assert_eq!(report.runs.len(), 4);
        let text = render_text(&report);
        assert!(text.contains("mach-wait-until"));
        let json = to_json(&report).to_pretty_string();
        assert!(json.contains("\"reanchors\""));
        assert!(json.contains("\"cpu_fraction\""));
    }
}
