//! ADR 0010 decision 1, end to end and on a clock that only moves when
//! this test moves it: a free-running sender, a free-running display, and
//! an hour of the two disagreeing.
//!
//! The unit tests in `rate.rs` and `pacing.rs` check the estimator and the
//! pacer separately. This one runs them together, against the *real*
//! delivery queue and the real frame pool, because the failure mode the
//! ADR describes is not a wrong number — it is a receiver that looks
//! perfect for four minutes and then starts stalling or growing a backlog
//! forever. Nothing shorter than a simulated hour can show that it does
//! not, and nothing that used real time could run it.
//!
//! Everything here is deterministic: a [`MockTimeBase`] advanced event by
//! event, integer arrival times, and a display whose refreshes are exactly
//! periodic. Run it twice and it says the same thing.

use std::sync::Arc;
use std::time::Duration;

use lunalux_sdp::model::Rational;
use lunalux_stream::{
    channel, DisplayPacer, FrameIntegrity, FramePool, FrameReceiver, PacingStats, RateEstimate,
    RateEstimator, RateState, Tick, VideoFrame,
};
use lunalux_timebase::{MockTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::VIDEO_RTP_CLOCK_HZ;

/// The display's own refresh period: a 60 Hz panel, to the nanosecond.
const DISPLAY_PERIOD_NS: i64 = 16_666_667;

/// Nominal stream rate. The sender's *declared* rate is always this; how
/// fast its clock actually runs is the variable.
const NOMINAL_FPS: u32 = 60;

/// One simulated hour of display refreshes.
const HOUR_REFRESHES: usize = 60 * 3600;

/// Delivery queue depth and frame pool size — the crate's own defaults,
/// so this measures what a real receiver would do.
const QUEUE: usize = 3;
const POOL: usize = 6;

/// What one simulated run produced.
#[derive(Debug)]
struct Outcome {
    pacing: PacingStats,
    estimate: RateEstimate,
    /// Frames the session had to evict because the display was not taking
    /// them: the number that must stay at zero.
    evictions: u64,
    /// The deepest the delivery queue ever got.
    max_queued: usize,
    /// The oldest a frame ever was when it went on screen, in
    /// nanoseconds: the "no slow drift into stall" measurement.
    max_presentation_age_ns: i64,
    frames_produced: u64,
    refreshes: usize,
}

impl Outcome {
    /// Frames a display running for this long *could* have shown.
    fn refreshes(&self) -> u64 {
        self.refreshes as u64
    }
}

/// A sender, a receiver's estimator, a delivery queue and a display, all
/// on one mock clock.
///
/// The sender emits frames every `source_period_ns` of that clock while
/// stamping each one with the *nominal* number of 90 kHz ticks — which is
/// exactly what a free-running sender does, since it counts its own clock
/// and has no idea ours differs. The estimator sees each frame as the
/// session would (index, RTP timestamp, arrival) and its answer drives the
/// pacer, which is driven once per display refresh.
struct Simulation {
    clock: Arc<MockTimeBase>,
    pool: FramePool,
    tx: lunalux_stream::FrameSender,
    frames: FrameReceiver,
    estimator: RateEstimator,
    pacer: DisplayPacer,
    source_period_ns: i64,
    ticks_per_frame: u32,
    index: u64,
    rtp: u32,
    next_arrival_ns: i64,
    next_refresh_ns: i64,
    outcome: Outcome,
}

impl Simulation {
    fn new(drift_ppm: f64) -> Self {
        let (tx, frames) = channel(QUEUE).expect("a valid queue");
        let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
        Self {
            clock: Arc::new(MockTimeBase::new()),
            pool: FramePool::for_geometry(&format, 2, 2, POOL).expect("a tiny pool"),
            tx,
            frames,
            estimator: RateEstimator::new(Rational::new(NOMINAL_FPS, 1)),
            pacer: DisplayPacer::new(Rational::new(NOMINAL_FPS, 1)),
            source_period_ns: source_period_ns(NOMINAL_FPS, drift_ppm),
            ticks_per_frame: VIDEO_RTP_CLOCK_HZ / NOMINAL_FPS,
            index: 0,
            rtp: 0,
            next_arrival_ns: 0,
            next_refresh_ns: 0,
            outcome: Outcome {
                pacing: PacingStats::default(),
                estimate: RateEstimate::default(),
                evictions: 0,
                max_queued: 0,
                max_presentation_age_ns: 0,
                frames_produced: 0,
                refreshes: 0,
            },
        }
    }

    /// Change what the sender is doing from here on — a rate step, or a
    /// clock that suddenly runs at a different offset.
    fn retune(&mut self, fps: u32, drift_ppm: f64) {
        self.source_period_ns = source_period_ns(fps, drift_ppm);
        self.ticks_per_frame = VIDEO_RTP_CLOCK_HZ / fps;
    }

    /// Run until `refreshes` display refreshes have happened, processing
    /// arrivals and refreshes in strict time order.
    fn run(&mut self, refreshes: usize) {
        let target = self.outcome.refreshes + refreshes;
        while self.outcome.refreshes < target {
            if self.next_arrival_ns <= self.next_refresh_ns {
                self.advance_to(self.next_arrival_ns);
                self.deliver();
                self.next_arrival_ns += self.source_period_ns;
            } else {
                self.advance_to(self.next_refresh_ns);
                self.refresh();
                self.next_refresh_ns += DISPLAY_PERIOD_NS;
            }
        }
        self.outcome.pacing = self.pacer.stats();
        self.outcome.estimate = self.estimator.estimate();
    }

    fn advance_to(&mut self, ns: i64) {
        let now = self.clock.now().0;
        if ns > now {
            self.clock.advance(Duration::from_nanos((ns - now) as u64));
        }
    }

    /// One frame off the wire: assembled, measured, and handed to the
    /// delivery queue exactly as a session does it.
    fn deliver(&mut self) {
        let arrival = self.clock.now();
        let data = self
            .pool
            .acquire()
            .expect("the pool never runs dry: nothing holds more frames than it should");
        let frame = VideoFrame {
            format: VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            width: 2,
            height: 2,
            data,
            rtp_time: self.rtp,
            arrival,
            integrity: FrameIntegrity::Complete,
            index: self.index,
        };
        self.estimator.observe(frame.index, frame.rtp_time, arrival);
        self.index += 1;
        self.rtp = self.rtp.wrapping_add(self.ticks_per_frame);
        self.outcome.frames_produced += 1;
        if self.tx.send(frame).dropped_a_frame() {
            self.outcome.evictions += 1;
        }
        self.outcome.max_queued = self.outcome.max_queued.max(self.frames.queued());
    }

    /// One display refresh.
    fn refresh(&mut self) {
        let now = self.clock.now();
        self.pacer.update(&self.estimator.estimate());
        if let Tick::Show(frame) = self.pacer.tick(&self.frames, now) {
            self.outcome.max_presentation_age_ns = self
                .outcome
                .max_presentation_age_ns
                .max(now.0 - frame.arrival.0);
        }
        self.outcome.refreshes += 1;
    }
}

/// The wall-clock interval between frames of a sender running `fps`
/// nominal whose clock is `drift_ppm` fast relative to ours.
fn source_period_ns(fps: u32, drift_ppm: f64) -> i64 {
    (1_000_000_000.0 / f64::from(fps) / (1.0 + drift_ppm / 1e6)).round() as i64
}

/// Frames the two clocks differ by over a run — the ADR's arithmetic,
/// written out so the assertions below are checking a prediction rather
/// than a number somebody once observed.
fn expected_events(outcome: &Outcome) -> f64 {
    (outcome.frames_produced as f64 - outcome.refreshes() as f64).abs()
}

/// The headline: a sender 50 ppm fast, held for a simulated hour.
///
/// ADR 0010's own prediction is a frame gained every five or six minutes,
/// so roughly eleven skips in an hour. What must *not* happen is the
/// backlog growing: an hour of an extra frame every 5.5 minutes with no
/// skipping would be eleven frames of queue, and the queue holds three.
#[test]
fn fifty_ppm_fast_for_an_hour_skips_and_never_runs_away() {
    let mut sim = Simulation::new(50.0);
    sim.run(HOUR_REFRESHES);
    let outcome = &sim.outcome;

    assert_eq!(outcome.estimate.state, RateState::Locked);
    let drift = outcome.estimate.drift_ppm().expect("a locked estimate");
    assert!((drift - 50.0).abs() < 1.0, "measured {drift} ppm");

    let expected = expected_events(outcome);
    assert!(
        (outcome.pacing.frames_skipped_pacing as f64 - expected).abs() <= 2.0,
        "the sender produced {} frames into {} refreshes, so ~{expected:.1} had to be \
         skipped; pacer says {:?}",
        outcome.frames_produced,
        outcome.refreshes(),
        outcome.pacing
    );
    assert_eq!(
        outcome.evictions, 0,
        "the display kept up, so the session never evicted: {outcome:?}"
    );
    assert!(
        outcome.max_queued <= QUEUE,
        "queue reached {}",
        outcome.max_queued
    );
    assert_eq!(
        outcome.pacing.schedule_resyncs, 0,
        "the estimate was good enough that the relief valve never fired"
    );
    // No slow drift into stall: the oldest frame ever shown is still only
    // a couple of frame periods old, at the end of the hour as at the
    // start.
    assert!(
        outcome.max_presentation_age_ns < 3 * DISPLAY_PERIOD_NS,
        "presentation age reached {} ms",
        outcome.max_presentation_age_ns as f64 / 1e6
    );
}

/// The other direction: a sender 50 ppm slow repeats a frame every five or
/// six minutes and never starves.
#[test]
fn fifty_ppm_slow_for_an_hour_repeats_and_never_stalls() {
    let mut sim = Simulation::new(-50.0);
    sim.run(HOUR_REFRESHES);
    let outcome = &sim.outcome;

    assert_eq!(outcome.estimate.state, RateState::Locked);
    let drift = outcome.estimate.drift_ppm().expect("a locked estimate");
    assert!((drift + 50.0).abs() < 1.0, "measured {drift} ppm");

    let expected = expected_events(outcome);
    // One extra repeat is allowed for the pacer's deliberate startup
    // delay, which costs exactly one refresh.
    assert!(
        (outcome.pacing.frames_repeated as f64 - expected).abs() <= 3.0,
        "{} refreshes for {} frames means ~{expected:.1} repeats; pacer says {:?}",
        outcome.refreshes(),
        outcome.frames_produced,
        outcome.pacing
    );
    assert_eq!(
        outcome.pacing.frames_skipped_pacing, 0,
        "a slow sender gives nothing to skip: {:?}",
        outcome.pacing
    );
    assert_eq!(outcome.evictions, 0);
    assert!(
        outcome.max_presentation_age_ns < 3 * DISPLAY_PERIOD_NS,
        "presentation age reached {} ms",
        outcome.max_presentation_age_ns as f64 / 1e6
    );
}

/// A sender whose clock matches ours: an hour with nothing to report,
/// which is the case a wrong adaptation policy ruins most visibly (judder
/// on a stream that is perfect).
#[test]
fn a_matched_sender_shows_every_frame_once_for_an_hour() {
    let mut sim = Simulation::new(0.0);
    sim.run(HOUR_REFRESHES);
    let outcome = &sim.outcome;

    assert_eq!(outcome.estimate.state, RateState::Locked);
    assert!(outcome.estimate.drift_ppm().unwrap().abs() < 1.0);
    assert_eq!(outcome.estimate.media_ppb, Some(0), "and the SDP is right");
    assert_eq!(outcome.pacing.frames_skipped_pacing, 0);
    assert!(
        outcome.pacing.frames_repeated <= 2,
        "only the startup delay: {:?}",
        outcome.pacing
    );
    assert_eq!(outcome.evictions, 0);
    assert_eq!(outcome.estimate.resets, 0);
}

/// The exaggerated case the viewer's `--drift-test` demonstrates: 500 ppm
/// is ten times the ADR's figure, so the events come ten times as often
/// and a person can watch the counters move. Half an hour is plenty.
#[test]
fn five_hundred_ppm_is_the_same_story_ten_times_as_fast() {
    let mut sim = Simulation::new(500.0);
    sim.run(HOUR_REFRESHES / 2);
    let outcome = &sim.outcome;

    let drift = outcome.estimate.drift_ppm().expect("a locked estimate");
    assert!((drift - 500.0).abs() < 2.0, "measured {drift} ppm");
    let expected = expected_events(outcome);
    assert!(
        expected > 50.0,
        "half an hour at 500 ppm should be dozens of events, not {expected}"
    );
    assert!(
        (outcome.pacing.frames_skipped_pacing as f64 - expected).abs() <= 3.0,
        "{:?} against ~{expected:.1} expected",
        outcome.pacing
    );
    assert_eq!(outcome.evictions, 0);
    assert!(outcome.max_presentation_age_ns < 3 * DISPLAY_PERIOD_NS);
}

/// A sender that halves its rate mid-run. Per `rate.rs`'s documented
/// resolution of the halving/loss ambiguity the estimator reads this as
/// frames going missing rather than as a rate change — so it keeps its
/// baseline — and the display arrives at the right picture regardless, by
/// holding the 60 fps schedule and repeating through the holes.
#[test]
fn a_halved_sender_rate_is_survived_without_losing_the_measurement() {
    let mut sim = Simulation::new(0.0);
    sim.run(60 * 60);
    assert_eq!(sim.estimator.estimate().resets, 0);
    let before = sim.pacer.stats();

    // The sender drops to 30 fps — half the display's refresh rate.
    sim.retune(30, 0.0);
    sim.run(60 * 120);
    let outcome = &sim.outcome;

    assert_eq!(
        outcome.estimate.resets, 0,
        "no reset, so the drift figure survived the change: {:?}",
        outcome.estimate
    );
    assert_eq!(outcome.estimate.state, RateState::Locked);
    assert!(
        outcome.estimate.drift_ppm().unwrap().abs() < 1.0,
        "and it is still right: {:?}",
        outcome.estimate.drift_ppm()
    );

    // Every frame is shown twice: over the two minutes after the change,
    // repeats and new frames are roughly equal — which is exactly what a
    // 30 fps stream on a 60 Hz display should look like.
    let shown = outcome.pacing.frames_shown - before.frames_shown;
    let repeated = outcome.pacing.frames_repeated - before.frames_repeated;
    assert!(
        shown.abs_diff(repeated) < shown / 10,
        "30 fps on a 60 Hz display is one repeat per frame, got {shown} shown / \
         {repeated} repeated"
    );
    assert_eq!(
        outcome.evictions, 0,
        "and nothing was lost across the change"
    );
    assert!(outcome.max_presentation_age_ns < 4 * DISPLAY_PERIOD_NS);
}

/// A rate change that is *not* near a multiple of the old one has no
/// reading that keeps the timeline continuous, so it does reset — once,
/// visibly — and the display follows the new cadence.
#[test]
fn a_rate_change_to_an_unrelated_cadence_resets_once_and_relearns() {
    let mut sim = Simulation::new(0.0);
    sim.run(60 * 60);
    let before = sim.pacer.stats();

    sim.retune(45, 0.0);
    sim.run(45 * 120);
    let outcome = &sim.outcome;

    assert_eq!(
        outcome.estimate.resets, 1,
        "one change, counted once: {:?}",
        outcome.estimate
    );
    assert_eq!(outcome.estimate.state, RateState::Locked);
    let fps = outcome
        .estimate
        .source_fps()
        .expect("the new rate was learned");
    assert!((fps - 45.0).abs() < 0.05, "relearned {fps} fps");
    assert_eq!(outcome.evictions, 0);

    let shown = outcome.pacing.frames_shown - before.frames_shown;
    assert!(shown > 0, "and the display kept showing frames across it");
}

/// The estimate that drives all of the above is published where a
/// monitoring thread can read it, not only where the session can.
#[test]
fn the_estimate_survives_the_trip_through_the_stats_snapshot() {
    let stats = lunalux_stream::SessionStats::default();
    assert_eq!(
        stats.snapshot().rate,
        RateEstimate::default(),
        "nothing measured yet reads as nothing known, not as zero ppm"
    );
    assert_eq!(stats.snapshot().rate.drift_ppb, None);

    let estimate = RateEstimate {
        state: RateState::Locked,
        source_period_ns: Some(16_683_333),
        media_ppb: Some(-999_001),
        drift_ppb: Some(50_400),
        baseline_frames: 1234,
        resets: 2,
    };
    stats.set_rate(estimate);
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.rate, estimate);
    assert_eq!(snapshot.rate.drift_ppm(), Some(50.4));

    stats.record_latency_ns(20_000_000);
    let latency = stats.snapshot().latency;
    assert_eq!(latency.samples, 1);
    assert_eq!(latency.max_ns, Some(20_000_000));
    assert!(latency.p99_ns.is_some());
}

/// `MediaTime` is the pacer's input, and it must be the *session's*
/// timebase: a schedule anchored to one clock and compared against another
/// is the bug this whole module exists to prevent.
#[test]
fn the_pacer_and_the_arrivals_share_one_clock() {
    let clock = MockTimeBase::new();
    let (tx, frames) = channel(QUEUE).expect("a valid queue");
    let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
    let pool = FramePool::for_geometry(&format, 2, 2, POOL).expect("a tiny pool");
    let mut pacer = DisplayPacer::new(Rational::new(NOMINAL_FPS, 1));

    let frame = VideoFrame {
        format,
        width: 2,
        height: 2,
        data: pool.acquire().expect("a buffer"),
        rtp_time: 0,
        arrival: clock.now(),
        integrity: FrameIntegrity::Complete,
        index: 0,
    };
    tx.send(frame);

    // Not due yet: the pacer holds the first frame for its startup delay.
    assert!(matches!(pacer.tick(&frames, clock.now()), Tick::Idle));
    clock.advance(Duration::from_millis(20));
    let tick = pacer.tick(&frames, clock.now());
    assert_eq!(tick.frame().expect("now due").index, 0);
    assert!(tick.is_new());
}
