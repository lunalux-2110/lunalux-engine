//! How long a frame takes to get from the wire to the consumer.
//!
//! The gap M2-HW-01 flagged. That session measured arrival→delivery with a
//! standalone harness because `SessionStatsSnapshot` carried no such field,
//! and its number (p50 113 ms) was void anyway — it was taken through 72%
//! packet loss, where reassembly spends most of its time waiting for
//! packets that never come. M2-06 fixed the throughput; this is the same
//! measurement, built in, so nobody has to write the harness again.
//!
//! **What is measured**: from `VideoFrame::arrival` — the kernel receive
//! stamp of the frame's *first* packet, which frame-model.md chose
//! precisely so latency could be measured from it — to the moment the
//! session hands the frame to the delivery queue. So it covers the frame's
//! own transmission time on the wire (a 1080p60 frame occupies most of its
//! frame period), reassembly, and pixel placement. It does **not** cover
//! whatever the consumer then does with it; a display's own latency is the
//! display's to report.
//!
//! **Instrument, not just number** (M3-04): `VideoFrame::arrival` is only
//! as precise as the backend that produced it, and the two backends are
//! not the same instrument. `lunalux_net::RxPacket`'s docs have the detail;
//! the short version is that the socket path timestamps every datagram
//! individually, while Darwin's BPF path (`ReceivePath::Bpf`, no
//! monotonic-domain kernel timestamp available at all) anchors once per
//! `read()` batch and recovers relative spacing from the kernel's own
//! `bh_tstamp` deltas within it — measured (10 s at 1080p60) as usually a
//! single frame per batch, occasionally up to a few hundred spanning up to
//! ~2 ms. A `LatencySnapshot` alone cannot tell you which applies: pair it
//! with [`crate::Receiver::receive_path`] (kept out of this struct
//! deliberately — see `SessionStats::drain`'s doc for why a
//! host-dependent fact does not belong in a snapshot `oracle_replay`
//! checks bit-for-bit) before comparing a p99 across two runs, machines,
//! or backends.
//!
//! # Why a histogram
//!
//! Percentiles need a distribution, and the session thread cannot
//! allocate, cannot lock, and cannot afford to sort. So samples land in a
//! fixed array of atomic counters with logarithmic bucket widths — 16
//! sub-buckets per octave, so no bucket is more than 6.25% wide — read by
//! whichever thread wants a snapshot. Bucket 0 upwards covers 1 µs to
//! ~2.1 s; anything slower saturates into the top bucket, which is not a
//! resolution anyone needs (a two-second-old video frame is not late, it
//! is broken). The exact maximum is kept separately and exactly, and a
//! reported percentile is never allowed to exceed it.
//!
//! Percentiles are reported as the **top** of the bucket they fall in, so
//! a p99 of 20 ms means "99% of frames took at most 20 ms" and never
//! flatters the measurement. They are cumulative over the session's life,
//! which is what a run's summary line wants.

use std::sync::atomic::{AtomicU64, Ordering};

/// Sub-buckets per octave, as a power of two. Four bits is 16 per octave:
/// at most 6.25% between a bucket's floor and its ceiling.
const SUB_BITS: u32 = 4;
const SUB: usize = 1 << SUB_BITS;

/// The last octave with its own buckets: microsecond values below 2^21
/// (~2.1 s) are resolved, everything above saturates.
const TOP_OCTAVE: usize = 20;

/// Buckets in the histogram: `SUB` linear ones for 0..15 µs, then `SUB`
/// per octave up to [`TOP_OCTAVE`].
pub(crate) const BUCKETS: usize = (TOP_OCTAVE - SUB_BITS as usize + 2) * SUB;

/// Which bucket a microsecond value belongs in.
///
/// Below `SUB` the mapping is the identity, which is what makes the linear
/// region and the exponential region join without a seam: at 16 µs the
/// octave is 4, the shift is 0, and the index comes out as 16 again.
fn bucket_of(micros: u64) -> usize {
    if micros < SUB as u64 {
        return micros as usize;
    }
    let octave = (63 - micros.leading_zeros()) as usize;
    if octave > TOP_OCTAVE {
        return BUCKETS - 1;
    }
    let shift = octave - SUB_BITS as usize;
    let sub = ((micros >> shift) & (SUB as u64 - 1)) as usize;
    (octave - SUB_BITS as usize + 1) * SUB + sub
}

/// The largest microsecond value that lands in `bucket`.
fn bucket_ceiling_micros(bucket: usize) -> u64 {
    if bucket < SUB {
        return bucket as u64;
    }
    let octave = bucket / SUB + SUB_BITS as usize - 1;
    let sub = (bucket % SUB) as u64;
    let shift = octave - SUB_BITS as usize;
    ((SUB as u64 + sub + 1) << shift) - 1
}

/// Arrival→delivery latency, accumulated on the session thread.
///
/// One `fetch_add` per frame (sixty a second, not two hundred and seventy
/// thousand), no allocation, no lock — the same discipline as every other
/// counter in this crate.
#[derive(Debug)]
pub(crate) struct LatencyHistogram {
    buckets: [AtomicU64; BUCKETS],
    samples: AtomicU64,
    max_ns: AtomicU64,
    /// Summed nanoseconds, for a mean that costs nothing to keep. At 60 fps
    /// and 100 ms a frame this overflows after ~97 million years.
    total_ns: AtomicU64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            samples: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
        }
    }
}

impl LatencyHistogram {
    /// Record one frame's arrival→delivery time.
    pub(crate) fn record(&self, ns: u64) {
        let bucket = bucket_of(ns / 1_000);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.samples.fetch_add(1, Ordering::Relaxed);
        self.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    /// Percentiles as of now.
    pub(crate) fn snapshot(&self) -> LatencySnapshot {
        let samples = self.samples.load(Ordering::Relaxed);
        if samples == 0 {
            return LatencySnapshot::default();
        }
        let max_ns = self.max_ns.load(Ordering::Relaxed);
        let mean_ns = self.total_ns.load(Ordering::Relaxed) / samples;

        // One pass, both percentiles: the buckets are read in order, and a
        // concurrent record can only ever make the tail heavier, never
        // reorder what has already been counted.
        let want_p50 = samples.div_ceil(2);
        let want_p99 = (samples * 99).div_ceil(100);
        let (mut seen, mut p50_ns, mut p99_ns) = (0u64, None, None);
        for (index, bucket) in self.buckets.iter().enumerate() {
            seen += bucket.load(Ordering::Relaxed);
            if p50_ns.is_none() && seen >= want_p50 {
                p50_ns = Some(bucket_ceiling_micros(index) * 1_000);
            }
            if seen >= want_p99 {
                p99_ns = Some(bucket_ceiling_micros(index) * 1_000);
                break;
            }
        }
        // A bucket ceiling is an upper bound on its contents, so a
        // percentile could otherwise be reported above the largest sample
        // actually seen. Claiming a latency nothing exhibited would be a
        // small lie in the direction this project cares most about.
        LatencySnapshot {
            samples,
            p50_ns: p50_ns.map(|ns| ns.min(max_ns)),
            p99_ns: p99_ns.map(|ns| ns.min(max_ns)),
            max_ns: Some(max_ns),
            mean_ns: Some(mean_ns),
        }
    }
}

/// Arrival→delivery latency for one session, as of one moment.
///
/// Field names are API, like every other counter here. Percentiles are
/// cumulative over the session's life and are the *top* of the histogram
/// bucket they fall in (at most 6.25% above the true value), clamped to
/// the largest sample actually seen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatencySnapshot {
    /// Frames measured. Zero means nothing has been delivered yet, and
    /// every other field is `None` rather than a confident zero.
    pub samples: u64,
    /// Median arrival→delivery time, nanoseconds.
    pub p50_ns: Option<u64>,
    /// 99th percentile arrival→delivery time, nanoseconds.
    pub p99_ns: Option<u64>,
    /// The worst single frame, exactly (not bucketed).
    pub max_ns: Option<u64>,
    /// Mean arrival→delivery time. Kept alongside the percentiles because
    /// a mean far from the median is itself the diagnosis.
    pub mean_ns: Option<u64>,
}

impl LatencySnapshot {
    /// Milliseconds, for display, of whichever figure is asked for.
    pub fn millis(ns: Option<u64>) -> Option<f64> {
        ns.map(|ns| ns as f64 / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_linear_and_exponential_regions_join_without_a_seam() {
        for micros in 0..64u64 {
            let bucket = bucket_of(micros);
            assert!(
                micros <= bucket_ceiling_micros(bucket),
                "{micros} µs fell in bucket {bucket}, whose ceiling is {}",
                bucket_ceiling_micros(bucket)
            );
            if bucket > 0 {
                assert!(
                    micros > bucket_ceiling_micros(bucket - 1),
                    "{micros} µs belongs one bucket lower"
                );
            }
        }
        // Below 16 µs the bucket *is* the value.
        assert_eq!(bucket_of(0), 0);
        assert_eq!(bucket_of(15), 15);
        assert_eq!(bucket_of(16), 16);
    }

    #[test]
    fn every_bucket_holds_what_it_claims_and_no_bucket_is_wider_than_a_sixteenth() {
        for bucket in 0..BUCKETS {
            let ceiling = bucket_ceiling_micros(bucket);
            assert_eq!(bucket_of(ceiling), bucket, "ceiling of bucket {bucket}");
            if bucket >= SUB {
                let floor = bucket_ceiling_micros(bucket - 1) + 1;
                assert!(
                    (ceiling - floor + 1) * 16 <= ceiling,
                    "bucket {bucket} spans {floor}..={ceiling}, wider than 6.25%"
                );
            }
        }
    }

    #[test]
    fn values_past_the_top_octave_saturate_rather_than_panicking() {
        assert_eq!(bucket_of(u64::MAX), BUCKETS - 1);
        assert_eq!(bucket_of(1 << 21), BUCKETS - 1);
        let histogram = LatencyHistogram::default();
        histogram.record(60 * 1_000_000_000);
        let snap = histogram.snapshot();
        assert_eq!(snap.samples, 1);
        assert_eq!(
            snap.max_ns,
            Some(60_000_000_000),
            "the maximum is exact even when the bucket saturates"
        );
    }

    #[test]
    fn nothing_measured_reports_nothing_rather_than_zero() {
        let snap = LatencyHistogram::default().snapshot();
        assert_eq!(snap, LatencySnapshot::default());
        assert_eq!(snap.p50_ns, None);
        assert_eq!(snap.samples, 0);
    }

    #[test]
    fn percentiles_land_within_a_bucket_of_the_truth() {
        let histogram = LatencyHistogram::default();
        // 990 frames at ~10 ms and 10 at ~100 ms: p50 is 10 ms, p99 is
        // 10 ms too (the 99th of 1000 is sample 990), and the max is 100.
        for _ in 0..990 {
            histogram.record(10_000_000);
        }
        for _ in 0..10 {
            histogram.record(100_000_000);
        }
        let snap = histogram.snapshot();
        assert_eq!(snap.samples, 1000);
        let p50 = snap.p50_ns.unwrap() as f64;
        assert!(
            (p50 - 10_000_000.0).abs() / 10_000_000.0 < 0.07,
            "p50 {p50} ns"
        );
        let p99 = snap.p99_ns.unwrap() as f64;
        assert!(
            (p99 - 10_000_000.0).abs() / 10_000_000.0 < 0.07,
            "p99 {p99} ns"
        );
        assert_eq!(snap.max_ns, Some(100_000_000));
        // One frame later, the 99th percentile has moved into the slow tail.
        for _ in 0..20 {
            histogram.record(100_000_000);
        }
        let snap = histogram.snapshot();
        assert!(snap.p99_ns.unwrap() > 50_000_000, "{:?}", snap.p99_ns);
    }

    #[test]
    fn a_percentile_never_exceeds_the_largest_sample_seen() {
        let histogram = LatencyHistogram::default();
        // 100 µs lands in a bucket whose ceiling is above 100 µs; the
        // reported percentile must still not claim more than was measured.
        histogram.record(100_000);
        let snap = histogram.snapshot();
        assert_eq!(snap.p50_ns, Some(100_000));
        assert_eq!(snap.p99_ns, Some(100_000));
        assert_eq!(snap.max_ns, Some(100_000));
        assert_eq!(snap.mean_ns, Some(100_000));
    }

    #[test]
    fn millis_is_a_display_helper_that_keeps_the_unknown_unknown() {
        assert_eq!(LatencySnapshot::millis(Some(16_666_667)), Some(16.666667));
        assert_eq!(LatencySnapshot::millis(None), None);
    }
}
