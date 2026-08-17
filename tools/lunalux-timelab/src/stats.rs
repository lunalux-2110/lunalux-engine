//! Percentile summaries — the only shape in which Timelab reports a number.
//!
//! Timing research lives and dies on tails, so nothing here ever returns a
//! bare mean: every measured quantity becomes a [`Summary`] with
//! p50/p90/p99/max alongside it (TR-01 methodology guard).

use crate::json::Json;

/// Distribution of one measured quantity, in whatever unit the caller fed
/// in (nanoseconds everywhere in this tool unless the field name says
/// otherwise).
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub n: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
    pub stddev: f64,
}

impl Summary {
    /// Summarizes `samples`, sorting them in place. `None` for an empty
    /// slice — an experiment that produced no data reports that fact rather
    /// than a zero.
    pub fn of(samples: &mut [f64]) -> Option<Summary> {
        if samples.is_empty() {
            return None;
        }
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let mean = samples.iter().sum::<f64>() / n as f64;
        let variance = samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n as f64;
        Some(Summary {
            n,
            min: samples[0],
            p50: percentile(samples, 0.50),
            p90: percentile(samples, 0.90),
            p99: percentile(samples, 0.99),
            max: samples[n - 1],
            mean,
            stddev: variance.sqrt(),
        })
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            ("n", Json::Int(self.n as i64)),
            ("min", Json::num(self.min)),
            ("p50", Json::num(self.p50)),
            ("p90", Json::num(self.p90)),
            ("p99", Json::num(self.p99)),
            ("max", Json::num(self.max)),
            ("mean", Json::num(self.mean)),
            ("stddev", Json::num(self.stddev)),
        ])
    }

    /// One-line text form with the values scaled to readable units.
    pub fn render_ns(&self) -> String {
        format!(
            "min={} p50={} p90={} p99={} max={} mean={}",
            fmt_ns(self.min),
            fmt_ns(self.p50),
            fmt_ns(self.p90),
            fmt_ns(self.p99),
            fmt_ns(self.max),
            fmt_ns(self.mean),
        )
    }
}

/// Nearest-index percentile over an already-sorted slice.
///
/// Index is `round(p * (n - 1))` — the same rule `lunalux-probe` uses for
/// its inter-packet p99, so percentiles mean one thing across the project.
/// Callers must sort first; [`Summary::of`] does.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    debug_assert!((0.0..=1.0).contains(&p));
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = (p * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Fraction of `samples` strictly greater than `threshold`.
pub fn fraction_above(samples: &[f64], threshold: f64) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    samples.iter().filter(|v| **v > threshold).count() as f64 / samples.len() as f64
}

/// Smallest non-zero absolute difference between consecutive readings —
/// how a clock's observable granularity is measured here.
///
/// Returns `None` when every consecutive pair was identical (the clock
/// never ticked during the run) — and note the converse trap: when *no*
/// pair was identical, the result is an upper bound on resolution, not a
/// measurement of it, because the clock ticked faster than we could read.
pub fn min_nonzero_step(readings: &[u64]) -> Option<u64> {
    readings
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]))
        .filter(|d| *d != 0)
        .min()
}

/// Fraction of consecutive readings that returned the same value.
pub fn repeat_fraction(readings: &[u64]) -> f64 {
    if readings.len() < 2 {
        return f64::NAN;
    }
    let repeats = readings.windows(2).filter(|w| w[0] == w[1]).count();
    repeats as f64 / (readings.len() - 1) as f64
}

/// Nanoseconds in the largest unit that keeps the number readable.
/// Sign is preserved — wakeup errors are routinely negative.
pub fn fmt_ns(v: f64) -> String {
    if !v.is_finite() {
        return "n/a".to_string();
    }
    let a = v.abs();
    if a < 1_000.0 {
        format!("{v:.1} ns")
    } else if a < 1_000_000.0 {
        format!("{:.3} us", v / 1_000.0)
    } else if a < 1_000_000_000.0 {
        format!("{:.3} ms", v / 1_000_000.0)
    } else {
        format!("{:.3} s", v / 1_000_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_has_no_summary() {
        assert_eq!(Summary::of(&mut []), None);
    }

    #[test]
    fn percentiles_land_on_expected_ranks() {
        let mut v: Vec<f64> = (1..=101).map(|i| i as f64).collect();
        let s = Summary::of(&mut v).unwrap();
        assert_eq!(s.n, 101);
        assert_eq!(s.min, 1.0);
        assert_eq!(s.max, 101.0);
        assert_eq!(s.p50, 51.0);
        assert_eq!(s.p90, 91.0);
        assert_eq!(s.p99, 100.0);
        assert_eq!(s.mean, 51.0);
    }

    #[test]
    fn summary_sorts_unsorted_input() {
        let mut v = vec![3.0, 1.0, 2.0];
        let s = Summary::of(&mut v).unwrap();
        assert_eq!((s.min, s.p50, s.max), (1.0, 2.0, 3.0));
    }

    #[test]
    fn single_sample_collapses_to_itself() {
        let s = Summary::of(&mut [7.0]).unwrap();
        assert_eq!(
            (s.min, s.p50, s.p99, s.max, s.stddev),
            (7.0, 7.0, 7.0, 7.0, 0.0)
        );
    }

    #[test]
    fn fraction_above_counts_strictly_greater() {
        assert_eq!(fraction_above(&[1.0, 2.0, 3.0, 4.0], 2.0), 0.5);
        assert!(fraction_above(&[], 0.0).is_nan());
    }

    #[test]
    fn min_nonzero_step_ignores_repeats() {
        assert_eq!(min_nonzero_step(&[10, 10, 13, 13, 100]), Some(3));
        assert_eq!(min_nonzero_step(&[5, 5, 5]), None);
        assert_eq!(min_nonzero_step(&[5]), None);
    }

    #[test]
    fn repeat_fraction_counts_identical_pairs() {
        assert_eq!(repeat_fraction(&[1, 1, 2, 2, 3]), 0.5);
        assert!(repeat_fraction(&[1]).is_nan());
    }

    #[test]
    fn fmt_ns_scales_and_keeps_sign() {
        assert_eq!(fmt_ns(41.6), "41.6 ns");
        assert_eq!(fmt_ns(-1500.0), "-1.500 us");
        assert_eq!(fmt_ns(2_500_000.0), "2.500 ms");
        assert_eq!(fmt_ns(3_000_000_000.0), "3.000 s");
        assert_eq!(fmt_ns(f64::NAN), "n/a");
    }
}
