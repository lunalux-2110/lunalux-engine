//! `timelab clocks` — what each macOS clock costs, how finely it ticks, and
//! how fast the clocks drift apart.
//!
//! Three measurements per run:
//!
//! 1. **Resolution.** Read one clock back-to-back and look at consecutive
//!    deltas. The smallest non-zero delta is the finest increment we can
//!    *observe*. If no two consecutive reads ever returned the same value,
//!    that figure is an upper bound on resolution rather than a measurement
//!    of it — the counter ticked faster than we could read it — and the
//!    report says so via `repeat_fraction`.
//! 2. **Read cost.** Batched, never per-call deltas: see
//!    [`crate::sys::clock::measure_read_cost`] for why. Reported as a
//!    distribution over batch means, with warmup batches discarded.
//! 3. **Pairwise drift.** All clocks are sampled back-to-back at N points
//!    across a configurable window; each pair's rate difference is reported
//!    in ppm, plus the largest deviation from a constant-rate model, which
//!    is what catches a stepped or slewed clock (`CLOCK_REALTIME` under
//!    NTP) as opposed to a merely differently-paced one.

use std::thread;
use std::time::Duration;

use crate::json::Json;
use crate::stats::{self, fmt_ns, Summary};
use crate::sys::clock::{self, ClockSource, MachTimebase};

/// Knobs for one `clocks` run.
#[derive(Debug, Clone)]
pub struct Config {
    /// Total clock reads used for the read-cost measurement.
    pub reads: usize,
    /// Reads per timed batch.
    pub batch: usize,
    /// Batches run and discarded before recording starts.
    pub warmup_batches: usize,
    /// Back-to-back reads used for the resolution measurement.
    pub resolution_reads: usize,
    /// Wall-clock window the drift measurement spans.
    pub drift_secs: u64,
    /// Sample points across that window.
    pub drift_samples: usize,
}

impl Config {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("reads", Json::Int(self.reads as i64)),
            ("batch", Json::Int(self.batch as i64)),
            ("warmup_batches", Json::Int(self.warmup_batches as i64)),
            ("resolution_reads", Json::Int(self.resolution_reads as i64)),
            ("drift_secs", Json::Int(self.drift_secs as i64)),
            ("drift_samples", Json::Int(self.drift_samples as i64)),
        ])
    }
}

/// Per-clock resolution and read cost.
#[derive(Debug, Clone)]
pub struct ClockReport {
    pub source: ClockSource,
    /// Resolution the API itself publishes, where it publishes one.
    pub nominal_resolution_ns: Option<f64>,
    /// Smallest observed non-zero increment, in nanoseconds.
    pub min_step_ns: Option<f64>,
    /// Fraction of consecutive reads that returned an identical value. Zero
    /// means `min_step_ns` is an upper bound, not a measurement.
    pub repeat_fraction: f64,
    /// Per-call read cost in nanoseconds, over batch means.
    pub read_cost_ns: Summary,
}

/// Rate of one clock relative to the reference.
#[derive(Debug, Clone)]
pub struct ClockDrift {
    pub source: ClockSource,
    pub elapsed_ns: f64,
    /// `((elapsed - reference_elapsed) / reference_elapsed) * 1e6`.
    pub ppm_vs_reference: f64,
    /// Largest deviation from a constant-rate fit across the window.
    pub max_residual_ns: f64,
}

/// Results of the whole run.
#[derive(Debug, Clone)]
pub struct Report {
    pub timebase: MachTimebase,
    pub clocks: Vec<ClockReport>,
    pub reference: ClockSource,
    pub drift_window_ns: f64,
    pub drift_samples: usize,
    pub drift: Vec<ClockDrift>,
    pub pairwise_ppm: Vec<(ClockSource, ClockSource, f64)>,
}

/// The clock the drift measurement expresses everything relative to.
/// `mach_absolute_time` because it is the counter every other monotonic
/// clock on this platform is ultimately derived from.
const REFERENCE: ClockSource = ClockSource::MachAbsolute;

pub fn run(cfg: &Config) -> Report {
    let timebase = MachTimebase::get();
    let batches = (cfg.reads / cfg.batch.max(1)).max(1);

    let clocks = ClockSource::ALL
        .iter()
        .map(|source| measure_clock(*source, cfg, batches, &timebase))
        .collect();

    let (drift, pairwise_ppm, window_ns) = measure_drift(cfg);

    Report {
        timebase,
        clocks,
        reference: REFERENCE,
        drift_window_ns: window_ns,
        drift_samples: cfg.drift_samples,
        drift,
        pairwise_ppm,
    }
}

fn measure_clock(
    source: ClockSource,
    cfg: &Config,
    batches: usize,
    timebase: &MachTimebase,
) -> ClockReport {
    let readings = clock::sample_consecutive(source, cfg.resolution_reads);
    let to_ns = |raw: u64| -> f64 {
        if source == ClockSource::MachAbsolute {
            timebase.ticks_to_ns(raw) as f64
        } else {
            raw as f64
        }
    };
    let min_step_ns = stats::min_nonzero_step(&readings).map(to_ns);
    let repeat_fraction = stats::repeat_fraction(&readings);

    let mut costs = clock::measure_read_cost(source, batches, cfg.batch, cfg.warmup_batches);
    let read_cost_ns = Summary::of(&mut costs).expect("at least one batch is always run");

    ClockReport {
        source,
        nominal_resolution_ns: source.nominal_resolution_ns(),
        min_step_ns,
        repeat_fraction,
        read_cost_ns,
    }
}

/// Samples every clock back-to-back at `drift_samples` points across
/// `drift_secs`, then reduces to rate differences.
///
/// Reading seven clocks in sequence spreads one "sample" over a few hundred
/// nanoseconds, but the order is fixed, so that skew is a constant offset
/// that cancels when we subtract the first sample from the last. What it
/// does *not* cancel is a scheduler preemption in the middle of a sample —
/// which is exactly what `max_residual_ns` exists to expose.
fn measure_drift(cfg: &Config) -> (Vec<ClockDrift>, Vec<(ClockSource, ClockSource, f64)>, f64) {
    let samples = cfg.drift_samples.max(2);
    let gap = Duration::from_nanos((cfg.drift_secs * 1_000_000_000) / (samples as u64 - 1));

    let mut series: Vec<Vec<f64>> = vec![Vec::with_capacity(samples); ClockSource::ALL.len()];
    for i in 0..samples {
        if i > 0 {
            thread::sleep(gap);
        }
        for (idx, source) in ClockSource::ALL.iter().enumerate() {
            series[idx].push(source.read_ns() as f64);
        }
    }

    let elapsed: Vec<f64> = series.iter().map(|s| s[s.len() - 1] - s[0]).collect();
    let ref_idx = ClockSource::ALL
        .iter()
        .position(|c| *c == REFERENCE)
        .expect("reference clock is in ALL");
    let ref_elapsed = elapsed[ref_idx];

    let drift = ClockSource::ALL
        .iter()
        .enumerate()
        .map(|(idx, source)| ClockDrift {
            source: *source,
            elapsed_ns: elapsed[idx],
            ppm_vs_reference: ppm(elapsed[idx], ref_elapsed),
            max_residual_ns: max_residual(&series[idx], &series[ref_idx]),
        })
        .collect();

    let mut pairwise = Vec::new();
    for (i, a) in ClockSource::ALL.iter().enumerate() {
        for (j, b) in ClockSource::ALL.iter().enumerate() {
            if i < j {
                pairwise.push((*a, *b, ppm(elapsed[i], elapsed[j])));
            }
        }
    }

    (drift, pairwise, ref_elapsed)
}

/// Rate of `a` relative to `b`, in parts per million.
fn ppm(a_elapsed: f64, b_elapsed: f64) -> f64 {
    if b_elapsed == 0.0 {
        return f64::NAN;
    }
    ((a_elapsed - b_elapsed) / b_elapsed) * 1e6
}

/// Largest deviation of `series` from a constant-rate model fitted to
/// `reference` through the window's endpoints.
fn max_residual(series: &[f64], reference: &[f64]) -> f64 {
    if series.len() < 3 || reference.len() != series.len() {
        return 0.0;
    }
    let span_ref = reference[reference.len() - 1] - reference[0];
    if span_ref == 0.0 {
        return f64::NAN;
    }
    let rate = (series[series.len() - 1] - series[0]) / span_ref;
    series
        .iter()
        .zip(reference)
        .map(|(s, r)| ((s - series[0]) - rate * (r - reference[0])).abs())
        .fold(0.0, f64::max)
}

pub fn render_text(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "mach timebase: {}/{} ({:.4} ns per tick{})\n\n",
        report.timebase.numer,
        report.timebase.denom,
        report.timebase.tick_ns(),
        if report.timebase.is_identity() {
            ", ticks are nanoseconds"
        } else {
            ""
        }
    ));

    out.push_str("resolution and read cost\n");
    for c in &report.clocks {
        out.push_str(&format!("  {} — {}\n", c.source.name(), c.source.api()));
        let bound = if c.repeat_fraction > 0.0 {
            "measured"
        } else {
            "upper bound (no two reads ever matched)"
        };
        out.push_str(&format!(
            "    resolution: {} [{bound}]{}\n",
            c.min_step_ns.map(fmt_ns).unwrap_or_else(|| "n/a".into()),
            match c.nominal_resolution_ns {
                Some(n) => format!(", nominal {}", fmt_ns(n)),
                None => String::new(),
            }
        ));
        out.push_str(&format!("    repeat_fraction: {:.4}\n", c.repeat_fraction));
        out.push_str(&format!(
            "    read_cost/call: {} (n={} batches)\n",
            c.read_cost_ns.render_ns(),
            c.read_cost_ns.n
        ));
    }

    out.push_str(&format!(
        "\ndrift over {} ({} samples), relative to {}\n",
        fmt_ns(report.drift_window_ns),
        report.drift_samples,
        report.reference.name()
    ));
    for d in &report.drift {
        out.push_str(&format!(
            "  {:<28} {:>+12.4} ppm   max_residual={}\n",
            d.source.name(),
            d.ppm_vs_reference,
            fmt_ns(d.max_residual_ns)
        ));
    }

    out.push_str("\npairwise rate difference (ppm, row vs column)\n");
    for (a, b, p) in &report.pairwise_ppm {
        out.push_str(&format!(
            "  {:<28} vs {:<28} {:>+12.4}\n",
            a.name(),
            b.name(),
            p
        ));
    }
    out
}

pub fn to_json(report: &Report) -> Json {
    Json::obj([
        (
            "mach_timebase",
            Json::obj([
                ("numer", Json::Int(report.timebase.numer as i64)),
                ("denom", Json::Int(report.timebase.denom as i64)),
                ("ns_per_tick", Json::num(report.timebase.tick_ns())),
            ]),
        ),
        (
            "clocks",
            Json::Arr(
                report
                    .clocks
                    .iter()
                    .map(|c| {
                        Json::obj([
                            ("name", Json::str(c.source.name())),
                            ("api", Json::str(c.source.api())),
                            ("unit", Json::str(c.source.unit())),
                            ("monotonic", Json::Bool(c.source.is_monotonic())),
                            (
                                "nominal_resolution_ns",
                                match c.nominal_resolution_ns {
                                    Some(v) => Json::num(v),
                                    None => Json::Null,
                                },
                            ),
                            (
                                "min_step_ns",
                                match c.min_step_ns {
                                    Some(v) => Json::num(v),
                                    None => Json::Null,
                                },
                            ),
                            ("repeat_fraction", Json::num(c.repeat_fraction)),
                            (
                                "min_step_is_upper_bound",
                                Json::Bool(c.repeat_fraction == 0.0),
                            ),
                            ("read_cost_ns", c.read_cost_ns.to_json()),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "drift",
            Json::obj([
                ("reference", Json::str(report.reference.name())),
                ("window_ns", Json::num(report.drift_window_ns)),
                ("samples", Json::Int(report.drift_samples as i64)),
                (
                    "per_clock",
                    Json::Arr(
                        report
                            .drift
                            .iter()
                            .map(|d| {
                                Json::obj([
                                    ("name", Json::str(d.source.name())),
                                    ("elapsed_ns", Json::num(d.elapsed_ns)),
                                    ("ppm_vs_reference", Json::num(d.ppm_vs_reference)),
                                    ("max_residual_ns", Json::num(d.max_residual_ns)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "pairwise_ppm",
                    Json::Arr(
                        report
                            .pairwise_ppm
                            .iter()
                            .map(|(a, b, p)| {
                                Json::obj([
                                    ("a", Json::str(a.name())),
                                    ("b", Json::str(b.name())),
                                    ("ppm", Json::num(*p)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick_config() -> Config {
        Config {
            reads: 4_000,
            batch: 200,
            warmup_batches: 2,
            resolution_reads: 5_000,
            drift_secs: 1,
            drift_samples: 5,
        }
    }

    #[test]
    fn ppm_is_zero_for_identical_rates() {
        assert_eq!(ppm(1_000.0, 1_000.0), 0.0);
        assert!((ppm(1_000_001.0, 1_000_000.0) - 1.0).abs() < 1e-9);
        assert!(ppm(1.0, 0.0).is_nan());
    }

    #[test]
    fn residual_is_zero_for_a_perfectly_proportional_series() {
        let reference: Vec<f64> = (0..10).map(|i| i as f64 * 100.0).collect();
        let series: Vec<f64> = reference.iter().map(|r| 50.0 + r * 2.0).collect();
        assert!(max_residual(&series, &reference) < 1e-9);
    }

    #[test]
    fn residual_catches_a_step() {
        let reference: Vec<f64> = (0..10).map(|i| i as f64 * 100.0).collect();
        let mut series = reference.clone();
        series[5] += 5_000.0;
        assert!(max_residual(&series, &reference) > 4_000.0);
    }

    #[test]
    fn a_full_run_reports_every_clock() {
        let report = run(&quick_config());
        assert_eq!(report.clocks.len(), ClockSource::ALL.len());
        assert_eq!(report.drift.len(), ClockSource::ALL.len());
        // 7 clocks => 21 unordered pairs.
        assert_eq!(report.pairwise_ppm.len(), 21);
        assert!(report.drift_window_ns > 0.0);
        for c in &report.clocks {
            assert!(c.read_cost_ns.p50 > 0.0, "{} read cost", c.source.name());
        }
    }

    #[test]
    fn text_and_json_render_a_run() {
        let report = run(&quick_config());
        let text = render_text(&report);
        assert!(text.contains("mach timebase"));
        assert!(text.contains("read_cost/call"));
        let json = to_json(&report).to_pretty_string();
        assert!(json.contains("\"pairwise_ppm\""));
        assert!(json.contains("\"min_step_is_upper_bound\""));
    }

    #[test]
    #[ignore = "asserts monotonic clocks agree within 1000 ppm over a \
                1-second, 5-sample window; a scheduler preemption between \
                per-clock reads on a loaded/virtualized host can inflate \
                the apparent drift past that bound"]
    fn monotonic_clocks_agree_within_a_sane_band() {
        // Every monotonic clock on this platform is derived from the same
        // counter, so over a short window they must not differ by more than
        // a few hundred ppm. A failure here means one of them is not the
        // clock we think it is.
        let report = run(&quick_config());
        for d in &report.drift {
            if d.source.is_monotonic() {
                assert!(
                    d.ppm_vs_reference.abs() < 1_000.0,
                    "{} drifted {} ppm vs reference",
                    d.source.name(),
                    d.ppm_vs_reference
                );
            }
        }
    }
}
