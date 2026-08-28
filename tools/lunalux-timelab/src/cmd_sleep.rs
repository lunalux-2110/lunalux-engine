//! `timelab sleep` — can a userspace macOS thread hold a packet cadence?
//!
//! Each run paces a thread to the absolute deadline schedule documented in
//! [`crate::pacing`] and records where it actually woke up, for every
//! combination of wait strategy, target interval and thread priority.
//!
//! The wait strategies and the loop itself live in [`crate::pacing`]; the
//! priority APIs in [`crate::sys::priority`]. What this module adds is the
//! matrix, the per-combination thread, and the report.

use std::thread;

use crate::json::Json;
use crate::pacing::{self, Outcome};
use crate::stats::{fmt_ns, Summary};
use crate::sys::priority::{self, PriorityKind, PriorityOutcome};

pub use crate::pacing::Method;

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
        pacing::samples_for(self.samples, self.max_run_secs, interval_ns)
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
        let priority = priority::apply(prio, interval_ns);
        let Outcome {
            error_ns,
            achieved_interval_ns,
            reanchors,
            late_fraction,
            cpu_fraction,
            wall_ns,
            ..
        } = pacing::pace(method, interval_ns, spin_margin_ns, warmup, samples);

        RunReport {
            method,
            interval_ns,
            priority,
            error_ns,
            achieved_interval_ns,
            reanchors,
            late_fraction,
            cpu_fraction,
            wall_ns,
        }
    })
    .join()
    .expect("measurement thread does not panic")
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
    #[ignore = "asserts a busy-spin's median wakeup error is under 1 \
                microsecond; a scheduler preemption mid-spin on a \
                loaded/virtualized host can push the median error past \
                that bound"]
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
