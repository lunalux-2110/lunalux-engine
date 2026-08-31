//! How long the window takes to *answer* — the number behind "it feels
//! like it waits a moment before I'm allowed to drag it" (P-02).
//!
//! macOS delivers mouse-down to an application by running its main thread's
//! run loop, and a window drag only begins once AppKit has had that event.
//! So the latency a person feels when they grab a title bar is not a
//! graphics figure at all: it is **how long the main thread is unavailable
//! to its own run loop**. A viewer that renders inline on the event-loop
//! thread is unavailable for as long as the redraw takes, vsync block
//! included, and the drag waits exactly that long.
//!
//! That is measurable without a mouse, and without a screen recording to
//! count frames in. [`Probe`] posts a wake-up to the event loop from
//! another thread every [`PROBE_INTERVAL`], carrying the instant it was
//! posted; the handler on the event-loop thread subtracts that from the
//! moment it runs. A `winit` proxy wake-up and a mouse-down are queued and
//! dispatched by the same run loop, so what comes back is the delay a
//! mouse-down posted at that instant would have suffered — reproducible,
//! scriptable, and comparable between two builds.
//!
//! It is a *proxy* for the real thing in one respect worth stating: it
//! measures the wait before the application can act on the event, not the
//! pixels of the window moving afterwards. That wait is the part this task
//! is about; the pixels after it are one frame in either build.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a probe wake-up is posted. Faster than a frame period at any
/// refresh rate this runs at, so a stall of a frame or more is sampled
/// several times rather than aliased against the redraw cadence, and slow
/// enough to be nothing on the machine's budget.
pub const PROBE_INTERVAL: Duration = Duration::from_millis(4);

/// One refresh at 60 Hz — the acceptance bar P-02 sets, and the line the
/// report prints its verdict against.
pub const ONE_FRAME_AT_60HZ: Duration = Duration::from_micros(16_667);

/// How much of the start of a run is "opening", not "running".
///
/// Opening a window is not free on any platform and is not what P-02 is
/// about: creating the window, asking for an adapter, building a device
/// and compiling pipelines all happen on the main thread before there is
/// anything to drag, and they are measured here because excluding them
/// silently would be the dishonest way round. The report gives the whole
/// run *and* the part after this, and says which is which — the second is
/// the number the acceptance criterion is about, and the first is the one
/// that stops it being a number chosen to look good.
pub const SETTLED_AFTER: Duration = Duration::from_secs(2);

/// The wake-up latencies one run collected.
///
/// Samples are kept rather than summarised as they arrive because the
/// question is about the tail: a mean says nothing about whether *this*
/// mousedown waited, and the worst case is the one a person notices.
#[derive(Debug)]
pub struct InputLatency {
    started: Instant,
    /// How far into the run each wake-up was posted, and how long it then
    /// waited. The offset is kept because *when* a stall happened decides
    /// what it means: one at 0.3 s is the window opening, and one at 12 s
    /// is the thing this task exists to remove.
    samples: Vec<(u64, u64)>,
}

impl InputLatency {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            // A minute of probing at PROBE_INTERVAL, so a scripted run
            // never reallocates mid-measurement.
            samples: Vec::with_capacity(16_384),
        }
    }

    /// Record one wake-up, posted at `posted`, that has just been handled.
    pub fn record(&mut self, posted: Instant) {
        let waited = posted.elapsed();
        let offset = posted.saturating_duration_since(self.started);
        self.samples
            .push((offset.as_nanos() as u64, waited.as_nanos() as u64));
    }

    /// Summarise the whole run.
    pub fn report(&self) -> LatencyReport {
        self.report_from(Duration::ZERO)
    }

    /// Summarise the part of the run that starts `after` in — the settled
    /// window, once the cost of opening a window is behind us.
    pub fn report_from(&self, after: Duration) -> LatencyReport {
        let after = after.as_nanos() as u64;
        let kept: Vec<(u64, u64)> = self
            .samples
            .iter()
            .copied()
            .filter(|(offset, _)| *offset >= after)
            .collect();
        let mut waits: Vec<u64> = kept.iter().map(|(_, wait)| *wait).collect();
        waits.sort_unstable();
        let worst = kept.iter().copied().max_by_key(|(_, wait)| *wait);
        LatencyReport {
            samples: waits.len() as u64,
            p50_ns: percentile(&waits, 0.50),
            p99_ns: percentile(&waits, 0.99),
            max_ns: worst.map(|(_, wait)| wait).unwrap_or(0),
            worst_at_ns: worst.map(|(offset, _)| offset).unwrap_or(0),
            over_one_frame: waits
                .iter()
                .filter(|ns| **ns > ONE_FRAME_AT_60HZ.as_nanos() as u64)
                .count() as u64,
        }
    }
}

impl Default for InputLatency {
    fn default() -> Self {
        Self::new()
    }
}

/// The `p`th percentile of an ascending slice, or zero when there is
/// nothing to take one of.
fn percentile(ascending: &[u64], p: f64) -> u64 {
    if ascending.is_empty() {
        return 0;
    }
    let rank = (p * (ascending.len() - 1) as f64).round() as usize;
    ascending[rank.min(ascending.len() - 1)]
}

/// What the input-latency measurement found, as the run report prints it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LatencyReport {
    pub samples: u64,
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
    /// How far into the run the worst wake-up was posted. A stall in the
    /// first moments is the window opening; a stall at ten seconds is a
    /// window that stops answering while it is being used.
    pub worst_at_ns: u64,
    /// Wake-ups that waited longer than one 60 Hz refresh — the ones a
    /// person grabbing the title bar would feel.
    pub over_one_frame: u64,
}

impl LatencyReport {
    /// The share of wake-ups that missed the one-frame bar, as a
    /// percentage. Zero samples is zero percent rather than a division by
    /// nothing.
    pub fn over_one_frame_percent(&self) -> f64 {
        if self.samples == 0 {
            return 0.0;
        }
        100.0 * self.over_one_frame as f64 / self.samples as f64
    }
}

impl std::fmt::Display for LatencyReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "p50 {:.2} ms / p99 {:.2} ms / worst {:.2} ms at +{:.1} s over {} wake-ups \
             ({} past one 60 Hz frame, {:.1}%)",
            self.p50_ns as f64 / 1e6,
            self.p99_ns as f64 / 1e6,
            self.max_ns as f64 / 1e6,
            self.worst_at_ns as f64 / 1e9,
            self.samples,
            self.over_one_frame,
            self.over_one_frame_percent(),
        )
    }
}

/// A thread posting timed wake-ups at the event loop. Dropping it stops
/// and joins that thread.
#[derive(Debug)]
pub struct Probe {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Probe {
    /// Start probing. `post` is handed the instant of each wake-up and
    /// should deliver it to the event loop; returning `false` (the event
    /// loop has gone away) stops the probe.
    pub fn start<F>(post: F) -> Self
    where
        F: Fn(Instant) -> bool + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("viewer-input-probe".into())
            .spawn({
                let stop = Arc::clone(&stop);
                move || {
                    while !stop.load(Ordering::Relaxed) {
                        // The instant is read as late as possible, and
                        // certainly after the sleep: the measurement is
                        // "how long from posting to being handled", so any
                        // time spent getting here belongs to neither side.
                        if !post(Instant::now()) {
                            return;
                        }
                        std::thread::sleep(PROBE_INTERVAL);
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_of_nothing_claims_nothing() {
        let report = InputLatency::new().report();
        assert_eq!(report, LatencyReport::default());
        assert_eq!(report.over_one_frame_percent(), 0.0);
    }

    /// A recorded sample, without waiting for real time to pass: the
    /// wake-up is treated as posted `waited` ago, `at` into the run.
    fn record(latency: &mut InputLatency, at: Duration, waited: Duration) {
        latency
            .samples
            .push((at.as_nanos() as u64, waited.as_nanos() as u64));
    }

    #[test]
    fn the_report_is_about_the_tail_not_the_mean() {
        let mut latency = InputLatency::new();
        // Ninety-nine instant wake-ups and one that waited 40 ms: a mean
        // would call this 0.4 ms and healthy. It is not — one grab in a
        // hundred waited two and a half frames.
        for i in 0..99 {
            record(
                &mut latency,
                Duration::from_millis(i * 4),
                Duration::from_micros(50),
            );
        }
        record(
            &mut latency,
            Duration::from_millis(400),
            Duration::from_millis(40),
        );
        let report = latency.report();
        assert_eq!(report.samples, 100);
        assert_eq!(report.p50_ns, 50_000);
        assert_eq!(report.max_ns, 40_000_000);
        assert_eq!(report.worst_at_ns, 400_000_000);
        assert_eq!(report.over_one_frame, 1);
        assert!((report.over_one_frame_percent() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn one_sample_is_every_percentile_of_itself() {
        let mut latency = InputLatency::new();
        record(&mut latency, Duration::ZERO, Duration::from_millis(3));
        let report = latency.report();
        assert_eq!(
            (report.p50_ns, report.p99_ns, report.max_ns),
            (3_000_000, 3_000_000, 3_000_000)
        );
        assert_eq!(report.over_one_frame, 0);
    }

    /// The whole point of keeping offsets: a stall while the window was
    /// opening must not be reported as one while it was being used.
    #[test]
    fn the_settled_report_leaves_the_opening_out_and_says_so() {
        let mut latency = InputLatency::new();
        record(
            &mut latency,
            Duration::from_millis(300),
            Duration::from_millis(190),
        );
        for i in 0..100 {
            record(
                &mut latency,
                SETTLED_AFTER + Duration::from_millis(i * 4),
                Duration::from_micros(30),
            );
        }
        let whole = latency.report();
        assert_eq!(whole.samples, 101);
        assert_eq!(whole.max_ns, 190_000_000);
        assert_eq!(whole.over_one_frame, 1);

        let settled = latency.report_from(SETTLED_AFTER);
        assert_eq!(settled.samples, 100);
        assert_eq!(settled.max_ns, 30_000);
        assert_eq!(settled.over_one_frame, 0);
    }

    #[test]
    fn a_probe_posts_wake_ups_and_stops_when_dropped() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let probe = Probe::start(move |at| tx.send(at).is_ok());
        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the probe posts a wake-up");
        let second = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("and keeps posting");
        assert!(second >= first);
        drop(probe);
        // The channel is closed only once the probe thread has been joined,
        // which `drop` waits for.
        while rx.recv().is_ok() {}
    }
}
