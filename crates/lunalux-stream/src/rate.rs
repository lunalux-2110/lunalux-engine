//! What rate is the sender *actually* running at, and how does its clock
//! compare to ours? — ADR 0010 decision 1, in code.
//!
//! A free-running IPMX sender and a free-running receiver never share a
//! clock. At ±50 ppm the two disagree by one frame every five or six
//! minutes: slow enough that everything looks right for a long time, fast
//! enough that a display which *assumed* the rates matched will eventually
//! stall or run away. The ADR's instruction is to measure the relationship
//! rather than assume it, which is what this module does. The measurement
//! then drives [`crate::pacing`] at the display boundary.
//!
//! # Three numbers, three different questions
//!
//! The inputs are the two timelines a session already has for every frame
//! it assembles: the sender's **RTP timestamp** (90 kHz, the sender's own
//! media clock) and the frame's **arrival** (a kernel receive stamp on our
//! timebase). Comparing them different ways answers different questions,
//! and conflating them is how a clock problem gets blamed on a network:
//!
//! - **`media_ppm`** — sender media rate vs the rate its SDP declares,
//!   from RTP timestamps *alone*. Our clock does not enter into it, so
//!   this is exact and noise-free. It is non-zero when a description and a
//!   sender disagree: an SDP saying `exactframerate=60` in front of a
//!   sender emitting 60000/1001 reads as −1000 ppm here, and no amount of
//!   receiver-clock quality would change that.
//! - **`drift_ppm`** — the sender's media clock against *our* timebase.
//!   This is the ±50 ppm free-running figure ADR 0010 is about, and the
//!   one the display pacer needs: positive means the sender's clock is
//!   fast, frames arrive faster than we consume them, and something must
//!   eventually be skipped.
//! - **`source_fps`** — how fast frames actually arrive, in our clock's
//!   seconds. Approximately `nominal × (1 + media_ppm + drift_ppm)`, and
//!   it is the number the pacer schedules against, because a display
//!   cannot present a frame the sender has not sent yet no matter which of
//!   the two effects is responsible.
//!
//! # How it is measured
//!
//! Per-frame differencing is far too noisy for a ppm figure — one
//! millisecond of arrival jitter on a 16 ms frame period is 60 000 ppm —
//! so the estimator fits a straight line through *(media time, arrival
//! time)* over a long baseline. Least squares over N samples spanning T
//! seconds cuts jitter σ down to roughly `σ·√(12/N)/T`: at 60 fps with a
//! millisecond of jitter, that is ~160 ppm over a 2-second baseline and
//! ~5 ppm over 20 seconds, which is why those are the thresholds at which
//! this reports a value at all ([`RateState::Settling`]) and at which it
//! calls itself locked ([`RateState::Locked`]). The fit is kept over a
//! sliding window (two overlapping accumulators, so the baseline is always
//! between [`WINDOW`]/2 and [`WINDOW`]) rather than over all time, because
//! a receiver has to be able to follow a sender that changes.
//!
//! # Discontinuities
//!
//! The gate on what enters the fit is M3-01's lesson, generalised. The
//! question at each frame is *how many frame periods have passed*, and
//! the honest answer comes from the sender's own timestamps: round the
//! timestamp gap to the nearest multiple of the recent median period. If
//! the gap is not within [`GATE`] of a multiple — or is more than
//! [`MAX_MISSING_PERIODS`] of them — it is not a frame period at all: it
//! is a sender restart, an SSRC reuse, a looping replay, or a genuine
//! rate change.
//!
//! Inferring the count from timestamps rather than from the
//! [`VideoFrame::index`](crate::VideoFrame::index) gap is what makes the
//! gate immune to *loss*, and the distinction matters more than it looks.
//! Frames damaged by loss still arrive and still advance the index, so an
//! index gap would cope with those. Frames lost *entirely* — every packet
//! of them gone, which is an ordinary event on a link losing half its
//! packets — never reach the assembler at all, so the index advances by
//! one while the timestamps advance by two periods. Divide by the index
//! gap there and every such frame reads as the sender doubling its
//! period, which would reset the estimator over and over on exactly the
//! degraded link where a drift figure is most worth having.
//!
//! So a discontinuity here really is a discontinuity of the sender's
//! media timeline, and the honest response is to throw the baseline away
//! and start again — counted in [`RateEstimate::resets`], never silently.
//!
//! # The one ambiguity, and which way it is resolved
//!
//! A sender that halves its frame rate and a sender that keeps its rate
//! while every other frame goes missing produce *identical* wire
//! evidence: consecutive delivered frames, two nominal periods of
//! timestamp between them. No receiver can tell them apart, so this one
//! chooses, and the choice is **frames went missing**.
//!
//! Two reasons. The measurement: reading it as loss keeps the baseline,
//! and therefore keeps the drift figure, which is exactly what a link bad
//! enough to lose whole frames most needs; reading it as a rate change
//! throws away twenty seconds of measurement every time the link hiccups.
//! And the picture: the two readings put the same thing on screen anyway
//! — at "60 fps with half the frames missing" the schedule stays at
//! 16.7 ms and every second refresh finds nothing and repeats, which is
//! the same cadence as "30 fps" and is reported honestly as repeats
//! either way.
//!
//! A rate change that is *not* near a multiple of the old one — 60 to 45,
//! say — fails the gate and does reset, because there is no reading of it
//! that keeps the timeline continuous.

use lunalux_sdp::model::Rational;
use lunalux_timebase::MediaTime;
use st2110_core::VIDEO_RTP_CLOCK_HZ;

/// Frame periods kept for the scale below. About a third of a second at
/// 60 fps — long enough to be steady, short enough that a deliberate rate
/// change is the common case again within a few frames of the reset it
/// causes.
const SHORT_WINDOW: usize = 20;

/// Periods needed before the scale is trusted. Below this the index gap
/// is used instead: a scale built from one sample would lock the
/// estimator onto whatever the first two frames happened to look like.
const MIN_GATE_SAMPLES: usize = 4;

/// How far a frame period may sit from the recent scale and still count
/// as the same cadence. Wide on purpose: this separates *cadences*
/// (60 fps vs 50 fps is 20%) from noise, and RTP timestamps of a
/// 1000/1001 stream legitimately alternate between two adjacent integers.
const GATE: f64 = 0.25;

/// The slowest per-frame period that is still a frame period: one second
/// of the 90 kHz clock. Anything longer is a discontinuity, not 1 fps
/// video.
const MAX_PERIOD_TICKS: f64 = VIDEO_RTP_CLOCK_HZ as f64;

/// The fastest: one tick per frame, i.e. 90 000 fps. Nothing real is here;
/// it exists so a zero or negative period cannot enter the fit.
const MIN_PERIOD_TICKS: f64 = 1.0;

/// The most frame periods one timestamp gap may span and still count as a
/// gap rather than a break: one second at 60 fps.
///
/// Some bound is necessary, and not only because a second-long hole in a
/// video stream is worth re-anchoring over. A sender that restarts picks
/// an essentially random new timestamp, and *any* large gap is within
/// rounding distance of some multiple of the frame period — so without a
/// ceiling, a restart would be accepted as "sixty thousand frames passed"
/// about half the time. With one, the odds of a random restart slipping
/// through are this bound against the whole 32-bit timestamp space.
const MAX_MISSING_PERIODS: f64 = 60.0;

/// Baseline needed before any figure is published at all. Two seconds of
/// 60 fps is ~120 samples, which brings a millisecond of arrival jitter
/// down to roughly 160 ppm — coarse, but a real measurement, and better
/// than dashes for the first twenty seconds of a demo.
const SETTLE_SPAN_NS: i64 = 2_000_000_000;

/// Baseline needed before the estimate calls itself [`RateState::Locked`]:
/// ~5 ppm against a millisecond of jitter, which is a tenth of the ±50 ppm
/// this whole module exists for.
const LOCK_SPAN_NS: i64 = 20_000_000_000;

/// The longest baseline a fit is allowed to span before it is retired for
/// a fresher one. Two minutes: long enough that the reported ppm is steady
/// to well under a ppm, short enough that a receiver follows a sender
/// whose clock genuinely changes (a different source patched into the same
/// flow) rather than averaging the old and new senders together forever.
const WINDOW: i64 = 120_000_000_000;

/// Nanoseconds per second, as a float, for the several ratios below.
const NS_PER_SEC: f64 = 1_000_000_000.0;

/// Parts per billion in one part per million — the estimate's integer
/// figures are ppb so the whole snapshot stays exactly comparable.
const PPB_PER_PPM: f64 = 1000.0;

/// How much of a measurement there is behind an estimate.
///
/// Not a health signal: a settling estimator is not a fault, it is one
/// that has not been watching long enough yet, and a consumer should show
/// the distinction rather than present a coarse number as a precise one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateState {
    /// Not enough baseline for a figure at all, or enough for a coarse one
    /// but not for a trustworthy one. Values may be `None` or rough.
    #[default]
    Settling,
    /// At least [`LOCK_SPAN_NS`] of continuous frames behind the numbers.
    Locked,
}

impl std::fmt::Display for RateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RateState::Settling => "settling",
            RateState::Locked => "locked",
        })
    }
}

/// What the estimator currently believes about the sender.
///
/// The ppm figures are carried as **parts per billion in integers** rather
/// than as floats, for the same reason every other field of
/// [`SessionStatsSnapshot`](crate::SessionStatsSnapshot) is an integer: a
/// snapshot is a value a test compares exactly and a tool prints, and
/// 0.001 ppm of resolution is three orders of magnitude finer than
/// anything this measures. Use [`RateEstimate::media_ppm`] and
/// [`RateEstimate::drift_ppm`] for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RateEstimate {
    /// How much measurement is behind these numbers.
    pub state: RateState,
    /// How long one frame period of the sender's media timeline takes on
    /// *this receiver's* clock, in nanoseconds. `None` until a baseline
    /// exists. This is what a display paces against — note that it is the
    /// sender's cadence, not the rate frames happen to be arriving at: on
    /// a link losing whole frames the two differ, and a display should
    /// keep the sender's cadence and repeat, not slow down to match the
    /// damage.
    pub source_period_ns: Option<u64>,
    /// Sender media rate against the rate its SDP declares, in parts per
    /// billion, from RTP timestamps alone. Positive means the sender is
    /// sending *faster* than it said it would. `None` when the description
    /// declared no frame rate (a manually-configured receiver) or before a
    /// baseline exists.
    pub media_ppb: Option<i64>,
    /// The sender's media clock against this receiver's timebase, in parts
    /// per billion. Positive means the sender's clock runs fast: frames
    /// arrive faster than our clock expects them, and a display must
    /// eventually skip one. `None` before a baseline exists.
    pub drift_ppb: Option<i64>,
    /// Frames in the current fit. A consumer wanting "how sure is this?"
    /// beyond [`RateState`] can read it here.
    pub baseline_frames: u64,
    /// Times the estimator threw its baseline away because the sender's
    /// media timeline jumped (restart, SSRC reuse, looping replay, or a
    /// real rate change). Counted rather than silent, per the project's
    /// first rule about discarded things.
    pub resets: u64,
}

impl RateEstimate {
    /// Sender media rate vs its declared rate, in ppm, for display.
    pub fn media_ppm(&self) -> Option<f64> {
        self.media_ppb.map(|ppb| ppb as f64 / PPB_PER_PPM)
    }

    /// Sender media clock vs this receiver's clock, in ppm, for display.
    pub fn drift_ppm(&self) -> Option<f64> {
        self.drift_ppb.map(|ppb| ppb as f64 / PPB_PER_PPM)
    }

    /// Frames per second as they actually arrive, on the receiver's clock.
    pub fn source_fps(&self) -> Option<f64> {
        self.source_period_ns
            .filter(|ns| *ns > 0)
            .map(|ns| NS_PER_SEC / ns as f64)
    }

    /// Whether there is a figure to show at all.
    pub fn has_estimate(&self) -> bool {
        self.source_period_ns.is_some()
    }
}

/// One assembled frame, as the estimator sees it: an index, a point on the
/// sender's media timeline, and a point on ours.
#[derive(Debug, Clone, Copy)]
struct Sample {
    index: u64,
    /// RTP timestamp with the 32-bit wrap unwound (the 90 kHz clock wraps
    /// every ~13 hours, and a 13-hour frame period would fail every gate
    /// here for the wrong reason).
    media_ticks: i64,
    arrival_ns: i64,
}

/// A least-squares fit of arrival time against media time, accumulated
/// incrementally so a frame costs a handful of adds and no allocation.
///
/// `x` is media seconds since this fit's anchor, `y` is arrival seconds
/// since the same anchor; both are small numbers (at most [`WINDOW`]) so
/// the sums stay well inside f64's comfortable range.
#[derive(Debug, Clone, Copy, Default)]
struct Fit {
    started: bool,
    n: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
    /// Frame periods spanned, accumulated from what the timestamps say
    /// rather than from the index — see the module docs on lost frames.
    frames: u64,
    first: Option<Sample>,
    last: Option<Sample>,
}

impl Fit {
    fn start(&mut self, sample: Sample) {
        *self = Self {
            started: true,
            n: 1.0,
            first: Some(sample),
            last: Some(sample),
            ..Self::default()
        };
    }

    fn push(&mut self, sample: Sample, periods: u64) {
        let Some(first) = self.first else {
            self.start(sample);
            return;
        };
        let x = (sample.media_ticks - first.media_ticks) as f64 / VIDEO_RTP_CLOCK_HZ as f64;
        let y = (sample.arrival_ns - first.arrival_ns) as f64 / NS_PER_SEC;
        self.n += 1.0;
        self.sx += x;
        self.sy += y;
        self.sxx += x * x;
        self.sxy += x * y;
        self.frames += periods;
        self.last = Some(sample);
    }

    /// Arrival nanoseconds spanned so far — the baseline length.
    fn span_ns(&self) -> i64 {
        match (self.first, self.last) {
            (Some(first), Some(last)) => last.arrival_ns - first.arrival_ns,
            _ => 0,
        }
    }

    fn frames(&self) -> u64 {
        self.frames
    }

    /// Receiver seconds per media second. `None` when the fit is
    /// degenerate (too few points, or no media time spanned at all).
    fn slope(&self) -> Option<f64> {
        if self.n < 2.0 {
            return None;
        }
        let denominator = self.n * self.sxx - self.sx * self.sx;
        if denominator <= 0.0 {
            return None;
        }
        let slope = (self.n * self.sxy - self.sx * self.sy) / denominator;
        (slope.is_finite() && slope > 0.0).then_some(slope)
    }

    /// Media ticks per frame across the whole baseline. Exact: both terms
    /// are integers the sender chose, with no clock of ours involved.
    fn media_period_ticks(&self) -> Option<f64> {
        let (first, last) = (self.first?, self.last?);
        let frames = self.frames;
        if frames == 0 {
            return None;
        }
        let ticks = (last.media_ticks - first.media_ticks) as f64;
        (ticks > 0.0).then(|| ticks / frames as f64)
    }
}

/// Estimates a sender's rate and its clock's drift from the frames a
/// session assembles.
///
/// Fed one call per delivered frame from the session thread: a few dozen
/// floating-point operations, no allocation, no locks. See the module docs
/// for what the numbers mean and how they are arrived at.
#[derive(Debug)]
pub struct RateEstimator {
    /// Media ticks per frame the SDP declared, if it declared a rate.
    nominal_period_ticks: Option<f64>,
    /// Recent accepted periods, for the discontinuity gate's median.
    periods: [f64; SHORT_WINDOW],
    filled: usize,
    cursor: usize,
    /// The previous frame, for differencing.
    previous: Option<Sample>,
    /// The previous frame's raw (wrapping) RTP timestamp.
    previous_raw: u32,
    /// Running unwrapped media clock.
    media_ticks: i64,
    /// The fit currently being reported, and its successor. `next` starts
    /// halfway through `current`'s life and takes over when it retires, so
    /// the reported baseline is always at least half a [`WINDOW`] long.
    current: Fit,
    next: Fit,
    estimate: RateEstimate,
}

impl RateEstimator {
    /// An estimator for a stream whose SDP declared `frame_rate`.
    ///
    /// A zero-numerator rate means "not declared" (the manual-configuration
    /// case, where no SDP was at hand): everything still works except
    /// [`RateEstimate::media_ppb`], which has nothing to be a deviation
    /// *from* and stays `None` rather than being invented.
    pub fn new(frame_rate: Rational) -> Self {
        let nominal_period_ticks = (frame_rate.num > 0 && frame_rate.den > 0).then(|| {
            f64::from(VIDEO_RTP_CLOCK_HZ) * f64::from(frame_rate.den) / f64::from(frame_rate.num)
        });
        Self {
            nominal_period_ticks,
            periods: [0.0; SHORT_WINDOW],
            filled: 0,
            cursor: 0,
            previous: None,
            previous_raw: 0,
            media_ticks: 0,
            current: Fit::default(),
            next: Fit::default(),
            estimate: RateEstimate::default(),
        }
    }

    /// Observe one assembled frame and return the updated estimate.
    ///
    /// `index` and `rtp_time` are the frame's own; `arrival` is the receive
    /// stamp of its first packet, on the session's timebase.
    pub fn observe(&mut self, index: u64, rtp_time: u32, arrival: MediaTime) -> RateEstimate {
        match self.previous {
            None => self.anchor(index, rtp_time, arrival),
            Some(previous) => {
                let ticks = i64::from(rtp_time.wrapping_sub(self.previous_raw));
                let arrival_step = arrival.0 - previous.arrival_ns;
                // Both taken before `remember_period` moves the window on,
                // so the count and the judgement of whether it can be
                // trusted describe the same estimator state.
                let counted = self.count_scale().is_some();
                let periods = self.periods_spanned(ticks, index, previous.index);
                let period = ticks as f64 / periods;

                if !self.is_continuous(period, periods, arrival_step) {
                    self.estimate.resets += 1;
                    self.reset_baseline();
                    return self.anchor(index, rtp_time, arrival);
                }

                self.media_ticks += ticks;
                self.remember_period(period);
                let sample = Sample {
                    index,
                    media_ticks: self.media_ticks,
                    arrival_ns: arrival.0,
                };
                self.previous = Some(sample);
                self.previous_raw = rtp_time;
                self.extend(sample, periods as u64, counted);
                self.publish();
                self.estimate
            }
        }
    }

    /// The estimate as it stands, without observing anything.
    pub fn estimate(&self) -> RateEstimate {
        self.estimate
    }

    /// Begin a baseline at this frame.
    fn anchor(&mut self, index: u64, rtp_time: u32, arrival: MediaTime) -> RateEstimate {
        self.media_ticks = 0;
        let sample = Sample {
            index,
            media_ticks: 0,
            arrival_ns: arrival.0,
        };
        self.previous = Some(sample);
        self.previous_raw = rtp_time;
        self.current.start(sample);
        self.next = Fit::default();
        self.estimate.baseline_frames = 0;
        self.estimate
    }

    /// Throw away everything measured so far except the reset count: after
    /// a media-timeline jump, nothing before it says anything about what
    /// comes after.
    fn reset_baseline(&mut self) {
        let resets = self.estimate.resets;
        self.filled = 0;
        self.cursor = 0;
        self.current = Fit::default();
        self.next = Fit::default();
        self.estimate = RateEstimate {
            resets,
            ..RateEstimate::default()
        };
    }

    /// How many frame periods this timestamp gap spans.
    ///
    /// The sender's own timestamps answer it, rounded against a scale —
    /// which is what keeps entirely-lost frames from reading as a rate
    /// change (module docs). Only when there is no scale at all (a
    /// receiver configured without an SDP, in its first few frames) does
    /// the index gap have to stand in, and in the ordinary case of no loss
    /// the two agree exactly anyway.
    fn periods_spanned(&self, ticks: i64, index: u64, previous_index: u64) -> f64 {
        match self.count_scale() {
            Some(scale) if scale > 0.0 => (ticks as f64 / scale).round().max(1.0),
            _ => index.saturating_sub(previous_index).max(1) as f64,
        }
    }

    /// Whether this frame continues the sender's media timeline, or breaks
    /// it. See the module docs: the period is loss-immune by construction,
    /// so a break here is the sender's, not the network's.
    fn is_continuous(&self, period: f64, periods: f64, arrival_step: i64) -> bool {
        if !period.is_finite() || !(MIN_PERIOD_TICKS..=MAX_PERIOD_TICKS).contains(&period) {
            return false;
        }
        if !(1.0..=MAX_MISSING_PERIODS).contains(&periods) {
            // Too long a hole to call a gap. Whatever the sender did, the
            // measurement either side of it should not be joined up.
            return false;
        }
        if arrival_step <= 0 {
            // Frames must arrive in order and take some time doing it; a
            // clock that stood still or went backwards cannot be fitted
            // against.
            return false;
        }
        match self.observed_scale() {
            Some(scale) => (period - scale).abs() <= GATE * scale,
            None => true,
        }
    }

    fn remember_period(&mut self, period: f64) {
        self.periods[self.cursor] = period;
        self.cursor = (self.cursor + 1) % SHORT_WINDOW;
        self.filled = (self.filled + 1).min(SHORT_WINDOW);
    }

    /// The scale the gate works against: the **smallest** recent accepted
    /// period, or `None` while there are too few to trust.
    ///
    /// The smallest rather than the median or the mean, and the reason is
    /// the one asymmetry available here: frames going missing can only
    /// make an observed timestamp gap *larger* than one frame period,
    /// never smaller. So the minimum converges on the true period as soon
    /// as any one adjacent pair of frames arrives with nothing lost
    /// between them, and it cannot be dragged upwards by a link losing
    /// whole frames — which a median can, and did.
    ///
    /// Precision is not a concern even though a minimum is a coarser
    /// statistic than a median: this value is only ever used to *round*
    /// with, and rounding needs the scale to be right to within [`GATE`],
    /// not to the tick. The exact frame period is measured elsewhere, from
    /// the fit, where it is a ratio of integers and a 1000/1001 sender
    /// comes out at 1501.5 ticks rather than at either neighbour.
    fn observed_scale(&self) -> Option<f64> {
        if self.filled < MIN_GATE_SAMPLES {
            return None;
        }
        self.periods[..self.filled]
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min)
            .into()
    }

    /// The scale to *count* periods against, which is not quite the same
    /// question as the gate's.
    ///
    /// Until enough frames have been seen to have an observed scale, the
    /// rate the SDP declared stands in. That matters more than it sounds:
    /// counting is exact arithmetic on the sender's own integers, so a
    /// reference that is merely in the right neighbourhood makes every
    /// count right from the second frame onwards, and a link already
    /// losing whole frames when the session starts — the Blackmagic bench,
    /// where about a sixth never arrive — no longer has a bootstrap to
    /// get wrong. Before this, an index gap that undercounted during those
    /// first frames left a permanent deficit in the fit's frame total and
    /// a media-rate error decaying as 1/t: −1670 ppm at twenty seconds,
    /// −834 at forty, on a sender that was exactly on its declared rate.
    ///
    /// The declared rate is used *only* here, and never for the gate. A
    /// sender that disagrees with its own SDP by more than [`GATE`] must
    /// still be able to bootstrap — gating on a wrong declaration would
    /// reject every frame it ever sent, forever.
    fn count_scale(&self) -> Option<f64> {
        self.observed_scale().or(self.nominal_period_ticks)
    }

    /// Add a sample to the sliding pair of fits, retiring `current` for
    /// `next` once it has spanned a whole [`WINDOW`].
    ///
    /// `counted` says whether this sample's period count came from a
    /// scale or from the index gap. Only counted samples may join a fit:
    /// the media rate is the fit's tick total over its frame total, so a
    /// single guessed count leaves a permanent deficit in that
    /// denominator, visible as an error decaying as 1/t rather than as
    /// noise. An uncounted sample re-anchors the fit instead.
    fn extend(&mut self, sample: Sample, periods: u64, counted: bool) {
        if !counted {
            self.current.start(sample);
            self.next = Fit::default();
            return;
        }
        self.current.push(sample, periods);
        if self.next.started {
            self.next.push(sample, periods);
        } else if self.current.span_ns() >= WINDOW / 2 {
            self.next.start(sample);
        }
        if self.current.span_ns() >= WINDOW && self.next.started {
            self.current = self.next;
            self.next = Fit::default();
        }
    }

    /// Turn the current fit into the three published figures.
    fn publish(&mut self) {
        let span = self.current.span_ns();
        self.estimate.baseline_frames = self.current.frames();
        if span < SETTLE_SPAN_NS {
            self.estimate.state = RateState::Settling;
            return;
        }
        let (Some(slope), Some(media_period)) =
            (self.current.slope(), self.current.media_period_ticks())
        else {
            self.estimate.state = RateState::Settling;
            return;
        };

        // `slope` is receiver seconds per media second, so its reciprocal
        // is how much media time the sender produces per second of ours:
        // exactly the sense "the sender's clock is fast" should read
        // positive in.
        let drift = (1.0 / slope - 1.0) * 1e9;
        // One frame takes `media_period` ticks of the sender's clock,
        // which take `slope` times as long on ours.
        let source_period_ns = media_period / f64::from(VIDEO_RTP_CLOCK_HZ) * slope * NS_PER_SEC;

        self.estimate.drift_ppb = drift.is_finite().then(|| drift.round() as i64);
        self.estimate.source_period_ns = (source_period_ns.is_finite() && source_period_ns >= 1.0)
            .then(|| source_period_ns.round() as u64);
        self.estimate.media_ppb = self.nominal_period_ticks.and_then(|nominal| {
            let ppb = (nominal / media_period - 1.0) * 1e9;
            ppb.is_finite().then(|| ppb.round() as i64)
        });
        self.estimate.state = if span >= LOCK_SPAN_NS {
            RateState::Locked
        } else {
            RateState::Settling
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives an estimator with a synthetic cadence: `fps` nominal, with
    /// the sender's clock running `drift_ppm` fast relative to ours.
    ///
    /// The sender stamps every frame with the nominal number of 90 kHz
    /// ticks (that is what a sender does — it counts its own clock), while
    /// the wall-clock interval between arrivals is scaled by the drift.
    /// That is precisely a free-running sender whose crystal differs from
    /// ours, and the estimator should report `media_ppm ≈ 0` with
    /// `drift_ppm ≈ drift_ppm`.
    struct Cadence {
        estimator: RateEstimator,
        index: u64,
        rtp: u32,
        arrival_ns: f64,
        ticks_per_frame: u32,
        arrival_step_ns: f64,
    }

    impl Cadence {
        fn new(fps: u32, drift_ppm: f64) -> Self {
            let ticks_per_frame = VIDEO_RTP_CLOCK_HZ / fps;
            Self {
                estimator: RateEstimator::new(Rational::new(fps, 1)),
                index: 0,
                rtp: 0,
                arrival_ns: 0.0,
                ticks_per_frame,
                arrival_step_ns: NS_PER_SEC / f64::from(fps) / (1.0 + drift_ppm / 1e6),
            }
        }

        fn retune(&mut self, fps: u32, drift_ppm: f64) {
            self.ticks_per_frame = VIDEO_RTP_CLOCK_HZ / fps;
            self.arrival_step_ns = NS_PER_SEC / f64::from(fps) / (1.0 + drift_ppm / 1e6);
        }

        /// Advance one frame, optionally displacing its arrival by
        /// `jitter_ns` (which must not move the frame past its neighbours).
        fn frame(&mut self, jitter_ns: f64) -> RateEstimate {
            self.index += 1;
            self.rtp = self.rtp.wrapping_add(self.ticks_per_frame);
            self.arrival_ns += self.arrival_step_ns;
            self.estimator.observe(
                self.index,
                self.rtp,
                MediaTime((self.arrival_ns + jitter_ns).round() as i64),
            )
        }

        fn run(&mut self, frames: usize) -> RateEstimate {
            let mut last = self.estimator.estimate();
            for _ in 0..frames {
                last = self.frame(0.0);
            }
            last
        }
    }

    /// A sender that is exactly right: no media offset, no drift, and the
    /// estimate settles to the declared rate.
    #[test]
    fn an_exact_sender_reads_as_zero_offset_and_zero_drift() {
        let mut cadence = Cadence::new(60, 0.0);
        let estimate = cadence.run(60 * 30);
        assert_eq!(estimate.state, RateState::Locked);
        assert_eq!(estimate.media_ppb, Some(0));
        assert!(
            estimate.drift_ppm().unwrap().abs() < 1.0,
            "{:?}",
            estimate.drift_ppm()
        );
        let period = estimate
            .source_period_ns
            .expect("locked estimates a period");
        assert!(
            period.abs_diff(16_666_667) < 100,
            "16.667 ms expected, got {period} ns"
        );
        assert_eq!(estimate.resets, 0);
    }

    /// The ADR's number, in both directions: ±50 ppm must be reported as
    /// ±50 ppm and not as noise around zero.
    #[test]
    fn fifty_ppm_of_drift_is_measured_in_both_directions() {
        for wanted in [50.0f64, -50.0] {
            let mut cadence = Cadence::new(60, wanted);
            let estimate = cadence.run(60 * 30);
            assert_eq!(estimate.state, RateState::Locked);
            let drift = estimate.drift_ppm().expect("a locked estimate has drift");
            assert!(
                (drift - wanted).abs() < 1.0,
                "wanted {wanted} ppm, measured {drift} ppm"
            );
            // The sender's *timestamps* are exactly nominal — the whole
            // point of the split: this is a clock difference, not a sender
            // sending the wrong rate.
            assert_eq!(estimate.media_ppb, Some(0));
        }
    }

    /// A sender emitting 1000/1001 while its SDP claims the integer rate:
    /// visible in `media_ppm` (from the wire alone) and *not* in drift.
    #[test]
    fn a_sender_that_ignores_its_own_sdp_shows_up_as_a_media_offset() {
        let mut estimator = RateEstimator::new(Rational::new(60, 1));
        // 60000/1001 fps is 1501.5 ticks per frame: real senders alternate
        // 1501 and 1502, which is exactly the case the median gate has to
        // tolerate rather than call a discontinuity.
        let (mut rtp, mut arrival) = (0u32, 0i64);
        let mut estimate = RateEstimate::default();
        for index in 1..=(60 * 30u64) {
            rtp = rtp.wrapping_add(if index % 2 == 0 { 1501 } else { 1502 });
            arrival += 16_683_333; // 1001/1000 of 16.6667 ms
            estimate = estimator.observe(index, rtp, MediaTime(arrival));
        }
        assert_eq!(estimate.state, RateState::Locked);
        let media = estimate.media_ppm().expect("a declared rate to compare to");
        assert!(
            (media + 999.0).abs() < 2.0,
            "1000/1001 is about -999 ppm, measured {media} ppm"
        );
        assert!(
            estimate.drift_ppm().unwrap().abs() < 2.0,
            "the clocks agree; only the declaration is wrong"
        );
        assert_eq!(estimate.resets, 0, "1501/1502 alternation is not a jump");
    }

    /// A step in the sender's cadence is a discontinuity: counted, the
    /// baseline thrown away, and the new rate learned.
    #[test]
    fn a_rate_step_is_counted_once_and_then_relearned() {
        let mut cadence = Cadence::new(60, 0.0);
        let before = cadence.run(60 * 30);
        assert_eq!(before.state, RateState::Locked);
        assert_eq!(before.resets, 0);

        // 45 fps: not a multiple of 60, so there is no reading of the new
        // timestamps that continues the old timeline.
        cadence.retune(45, 0.0);
        let just_after = cadence.frame(0.0);
        assert_eq!(just_after.resets, 1, "the step is counted");
        assert_eq!(
            just_after.state,
            RateState::Settling,
            "and nothing measured before the step is claimed to describe after it"
        );

        let after = cadence.run(45 * 30);
        assert_eq!(after.state, RateState::Locked);
        assert_eq!(after.resets, 1, "one step, one reset — it does not re-trip");
        let fps = 1e9 / after.source_period_ns.unwrap() as f64;
        assert!((fps - 45.0).abs() < 0.01, "relearned {fps} fps");
        assert_eq!(
            after.media_ppb,
            Some(-250_000_000),
            "and the SDP, which still says 60, is now half a million ppm wrong — \
             which is the honest report, not a fault in the measurement"
        );
    }

    /// Frames lost *entirely* — no packet of them ever arrives, so the
    /// assembler never sees them and the index never counts them — must
    /// read as loss, not as the sender slowing down. This is the case an
    /// index-gap estimator gets wrong, and the reason the frame count is
    /// inferred from the sender's timestamps instead.
    #[test]
    fn frames_that_never_arrive_at_all_do_not_reset_the_estimator() {
        let mut estimator = RateEstimator::new(Rational::new(60, 1));
        let (mut rtp, mut arrival) = (0u32, 0i64);
        let mut index = 0u64;
        let mut estimate = RateEstimate::default();
        for step in 1..=(60 * 30u64) {
            // Every tenth frame vanishes without trace: two periods of
            // timestamp and of arrival time, but only one frame of index.
            let vanished = step % 10 == 0;
            index += 1;
            rtp = rtp.wrapping_add(if vanished { 3000 } else { 1500 });
            arrival += if vanished { 33_333_334 } else { 16_666_667 };
            estimate = estimator.observe(index, rtp, MediaTime(arrival));
        }
        assert_eq!(estimate.resets, 0, "a hole is not a rate change");
        assert_eq!(estimate.state, RateState::Locked);
        assert_eq!(
            estimate.media_ppb,
            Some(0),
            "the sender is still doing exactly 60; some of it did not arrive"
        );
        assert!(estimate.drift_ppm().unwrap().abs() < 1.0);
    }

    /// The bench's regression, in miniature. A link that is already
    /// losing whole frames when the session *starts* gives the estimator
    /// nothing clean to bootstrap from, and the first design let that
    /// contaminate the media rate permanently: the frame total came out
    /// short by a constant, so the reported offset decayed as 1/t instead
    /// of sitting at zero (−1670 ppm at twenty seconds, −834 at forty, on
    /// a sender that was exactly on rate).
    #[test]
    fn heavy_loss_from_the_very_first_frame_does_not_bias_the_media_rate() {
        let mut estimator = RateEstimator::new(Rational::new(60, 1));
        let (mut rtp, mut arrival) = (0u32, 0i64);
        let mut index = 0u64;
        let mut estimate = RateEstimate::default();
        // A sixth of frames vanish outright, starting immediately — the
        // Blackmagic link's shape. Frames 1 and 2 are among them, so the
        // bootstrap has no clean pair to look at until frame 4.
        for step in 1..=(60 * 60u64) {
            let vanished = step % 6 <= 2;
            index += 1;
            rtp = rtp.wrapping_add(if vanished { 3000 } else { 1500 });
            arrival += if vanished { 33_333_334 } else { 16_666_667 };
            estimate = estimator.observe(index, rtp, MediaTime(arrival));
        }
        assert_eq!(estimate.state, RateState::Locked);
        assert_eq!(
            estimate.media_ppb,
            Some(0),
            "the sender is exactly on its declared rate, however much of \
             it went missing"
        );
        assert!(estimate.drift_ppm().unwrap().abs() < 1.0);
        assert_eq!(estimate.resets, 0);
    }

    /// The documented ambiguity, pinned down so a later reader knows it
    /// was decided rather than overlooked: a sender that halves its rate
    /// is read as one whose frames are going missing, because the wire
    /// cannot tell the two apart and this reading keeps the measurement.
    #[test]
    fn a_halved_rate_is_read_as_missing_frames_and_keeps_the_baseline() {
        let mut cadence = Cadence::new(60, 0.0);
        let before = cadence.run(60 * 30);
        assert_eq!(before.state, RateState::Locked);

        cadence.retune(30, 0.0);
        let after = cadence.run(30 * 30);
        assert_eq!(after.resets, 0, "no reset, so no measurement was lost");
        assert_eq!(after.state, RateState::Locked);
        assert_eq!(
            after.media_ppb,
            Some(0),
            "the sender's declared 60 is still believed"
        );
        let fps = after.source_fps().expect("still locked");
        assert!(
            (fps - 60.0).abs() < 0.05,
            "the schedule stays on the 60 fps cadence, and the display \
             repeats through the holes: {fps}"
        );
    }

    /// Loss that still delivers a (damaged) frame leaves both the index
    /// gap and the timestamp gap intact, and must equally not reset.
    #[test]
    fn losing_frames_does_not_reset_the_estimator() {
        let mut estimator = RateEstimator::new(Rational::new(60, 1));
        let (mut rtp, mut arrival) = (0u32, 0i64);
        let mut index = 0u64;
        let mut estimate = RateEstimate::default();
        for step in 1..=(60 * 30u64) {
            // Every 50th frame, five frames in a row never arrive.
            let jump = if step % 50 == 0 { 6 } else { 1 };
            index += jump;
            rtp = rtp.wrapping_add(1500 * jump as u32);
            arrival += 16_666_667 * jump as i64;
            estimate = estimator.observe(index, rtp, MediaTime(arrival));
        }
        assert_eq!(estimate.resets, 0, "loss is the network's, not the clock's");
        assert_eq!(estimate.state, RateState::Locked);
        assert!(estimate.drift_ppm().unwrap().abs() < 1.0);
    }

    /// The 90 kHz clock wraps every ~13 hours. A wrap is arithmetic, not a
    /// discontinuity, and must not be counted as one.
    #[test]
    fn the_rtp_clock_wrapping_is_not_a_discontinuity() {
        let mut cadence = Cadence::new(60, 0.0);
        cadence.rtp = u32::MAX - 1500 * 10;
        let estimate = cadence.run(60 * 30);
        assert_eq!(estimate.resets, 0);
        assert_eq!(estimate.state, RateState::Locked);
        assert_eq!(estimate.media_ppb, Some(0));
    }

    /// The reason for a least-squares fit over a long baseline rather than
    /// per-frame differencing: a millisecond of arrival jitter is 60 000
    /// ppm on one frame period, and must not read as 60 000 ppm of drift.
    #[test]
    fn arrival_jitter_does_not_read_as_drift() {
        let mut cadence = Cadence::new(60, 50.0);
        // A deterministic ±1 ms sawtooth: no RNG, so this test says the
        // same thing on every machine.
        let mut estimate = RateEstimate::default();
        for i in 0..(60 * 40) {
            let jitter = ((i % 7) as f64 - 3.0) / 3.0 * 1_000_000.0;
            estimate = cadence.frame(jitter);
        }
        assert_eq!(estimate.state, RateState::Locked);
        let drift = estimate.drift_ppm().unwrap();
        assert!(
            (drift - 50.0).abs() < 5.0,
            "50 ppm under a millisecond of jitter, measured {drift} ppm"
        );
        assert_eq!(estimate.resets, 0, "jitter is not a media-timeline jump");
    }

    /// Nothing is published from a baseline too short to support it, and
    /// the state says so rather than a number implying precision.
    #[test]
    fn a_short_baseline_publishes_nothing_and_says_it_is_settling() {
        let mut cadence = Cadence::new(60, 0.0);
        let early = cadence.run(10);
        assert_eq!(early.state, RateState::Settling);
        assert_eq!(early.source_period_ns, None);
        assert_eq!(early.drift_ppb, None);

        // Two seconds in there is a figure, still flagged settling.
        let settling = cadence.run(60 * 3);
        assert_eq!(settling.state, RateState::Settling);
        assert!(settling.has_estimate());
    }

    /// A receiver configured without an SDP has nothing to compare the
    /// sender's rate *to*, and says so instead of inventing a nominal.
    #[test]
    fn an_undeclared_frame_rate_leaves_the_media_offset_unknown() {
        let mut estimator = RateEstimator::new(Rational::new(0, 1));
        let (mut rtp, mut arrival) = (0u32, 0i64);
        let mut estimate = RateEstimate::default();
        for index in 1..=(60 * 30u64) {
            rtp = rtp.wrapping_add(1500);
            arrival += 16_666_667;
            estimate = estimator.observe(index, rtp, MediaTime(arrival));
        }
        assert_eq!(estimate.media_ppb, None, "no declaration, no deviation");
        assert!(
            estimate.drift_ppm().unwrap().abs() < 1.0,
            "but the clock comparison never needed the SDP"
        );
        assert_eq!(estimate.state, RateState::Locked);
    }

    /// A looping replay that really does reset its timeline (the case
    /// M3-01's SESSION-NOTES describe) resets the estimator once per loop,
    /// visibly.
    #[test]
    fn a_timeline_that_jumps_backwards_is_counted_every_time() {
        let mut estimator = RateEstimator::new(Rational::new(60, 1));
        let mut arrival = 0i64;
        let mut index = 0u64;
        let mut estimate = RateEstimate::default();
        for _pass in 0..4u64 {
            for frame in 0..300u64 {
                index += 1;
                arrival += 16_666_667;
                estimate = estimator.observe(index, (frame * 1500) as u32, MediaTime(arrival));
            }
        }
        assert_eq!(
            estimate.resets, 3,
            "one per seam, and none for the first pass"
        );
    }

    /// A whole simulated hour at −50 ppm: the fit slides rather than
    /// growing without bound, and the answer is still right at the end.
    #[test]
    fn an_hour_of_drift_stays_measured_and_bounded() {
        let mut cadence = Cadence::new(60, -50.0);
        let estimate = cadence.run(60 * 3600);
        assert_eq!(estimate.state, RateState::Locked);
        let drift = estimate.drift_ppm().unwrap();
        assert!((drift + 50.0).abs() < 1.0, "measured {drift} ppm");
        assert!(
            estimate.baseline_frames <= 60 * (WINDOW / 1_000_000_000) as u64,
            "the fit slides: {} frames",
            estimate.baseline_frames
        );
        assert_eq!(estimate.resets, 0);
    }

    #[test]
    fn ppm_accessors_are_the_ppb_figures_scaled() {
        let estimate = RateEstimate {
            media_ppb: Some(-999_000),
            drift_ppb: Some(50_400),
            source_period_ns: Some(16_666_667),
            ..RateEstimate::default()
        };
        assert_eq!(estimate.media_ppm(), Some(-999.0));
        assert_eq!(estimate.drift_ppm(), Some(50.4));
        assert!((estimate.source_fps().unwrap() - 60.0).abs() < 1e-4);
        assert_eq!(RateState::default(), RateState::Settling);
        assert_eq!(RateState::Locked.to_string(), "locked");
        assert_eq!(RateState::Settling.to_string(), "settling");
    }
}
