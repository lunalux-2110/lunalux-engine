//! The display boundary: deciding, at each refresh, whether to put a new
//! frame up, show the last one again, or throw one away.
//!
//! ADR 0010 decision 1 says a receiver must never assume its clock runs at
//! the sender's rate. [`crate::rate`] measures the relationship; this is
//! what a display does about it. Two free-running clocks *will* disagree,
//! and there are exactly three honest responses to the disagreement:
//! repeat a frame when the sender is behind, skip one when it is ahead,
//! and count both so nobody has to guess afterwards.
//!
//! # Why the estimate drives this and not the queue
//!
//! The obvious implementation is "show whatever is in the queue, and if
//! there are several, show the newest" — which is exactly what the M3-01
//! viewer did. It is not wrong about the long run: a display cannot show
//! more frames than arrive. What it gets wrong is the *short* run, because
//! "is a frame here yet?" is a jittery question. One millisecond of
//! arrival jitter on a 16 ms period turns a perfectly matched sender into
//! a stream of repeat/skip pairs — visible judder, invented entirely by
//! the receiver, on a stream with nothing wrong with it.
//!
//! So the pacer schedules instead. It keeps a *due time* for the next
//! frame, advanced by the measured source period ([`RateEstimate::
//! source_period_ns`]) rather than by whatever the queue happens to hold,
//! and it lets a small buffer — one frame period, [`TARGET_DELAY_PERIODS`]
//! — absorb the jitter. Frames then go up on a smooth cadence, and repeat
//! and skip events happen only at the rate the two clocks actually differ
//! by: one every five or six minutes at ±50 ppm, which is the number ADR
//! 0010 predicts.
//!
//! Queue occupancy still has one job, and only one: a relief valve. If the
//! delivery queue ever fills, the session is one frame away from evicting
//! (and counting) a frame nobody asked it to drop, so the pacer drains to
//! the newest frame and re-anchors its schedule. That should never fire
//! with a sane estimate; when it does, [`PacingStats::schedule_resyncs`]
//! says so.
//!
//! # What "no estimate" does
//!
//! Before the estimator has a baseline — and for a receiver configured
//! with no SDP at all, where there is no nominal rate either — there is no
//! schedule to keep, and the pacer falls back to "show the newest frame
//! there is", counting anything it passes over. That is M3-01's behaviour
//! exactly: a sensible thing to do while waiting to know better, rather
//! than a cadence invented from nothing.

use lunalux_sdp::model::Rational;
use lunalux_timebase::MediaTime;

use crate::frame::VideoFrame;
use crate::queue::FrameReceiver;
use crate::rate::RateEstimate;

/// Frame periods of deliberate delay between a frame arriving and the
/// pacer being willing to show it. One period: enough to absorb ordinary
/// arrival jitter without a repeat, small enough that it costs one frame
/// time of latency and no more. The delivery queue's default depth (three)
/// leaves room for it with slack to spare.
const TARGET_DELAY_PERIODS: i64 = 1;

/// Nanoseconds per second.
const NS_PER_SEC: f64 = 1_000_000_000.0;

/// What the display should do this refresh.
///
/// Generic over the frame since LX-09 — a [`VideoFrame`] of packed bytes or
/// a [`crate::GpuVideoFrame`] of GPU planes — because the pacer never looks
/// inside one: it decides *when*, and a frame's pixels have no say in that.
#[derive(Debug)]
pub enum Tick<T = VideoFrame> {
    /// Put this frame on screen. Dropping it recycles its buffer, as ever.
    Show(T),
    /// Show the frame already on screen for another refresh. Either the
    /// schedule says the next frame is not due yet (an ordinary repeat on
    /// a stream slower than the display), or it is due and has not arrived
    /// (a late frame). Both are counted the same way, because both are the
    /// same thing to look at.
    Repeat,
    /// Nothing has ever arrived: there is no picture to repeat.
    Idle,
}

impl<T> Tick<T> {
    /// The frame to display, if this tick produced a new one.
    pub fn frame(&self) -> Option<&T> {
        match self {
            Tick::Show(frame) => Some(frame),
            Tick::Repeat | Tick::Idle => None,
        }
    }

    /// Whether a new frame goes up this refresh.
    pub fn is_new(&self) -> bool {
        matches!(self, Tick::Show(_))
    }
}

/// What the pacer has done, in the counter discipline the rest of the
/// engine uses: nothing is skipped or repeated without a name for it.
///
/// Field names are API, exactly like
/// [`SessionStatsSnapshot`](crate::SessionStatsSnapshot)'s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacingStats {
    /// Refreshes that put a new frame on screen.
    pub frames_shown: u64,
    /// Refreshes that showed the previous frame again — the sender is
    /// slower than the display, or a frame was late.
    pub frames_repeated: u64,
    /// Frames taken off the queue and deliberately not shown, because the
    /// schedule had already moved past them: the sender is faster than the
    /// display. Not loss — the alternative is unbounded delay.
    pub frames_skipped_pacing: u64,
    /// Times the schedule was thrown away and re-anchored because the
    /// delivery queue had filled. Should be zero on a healthy stream; a
    /// non-zero value means the rate estimate and reality disagreed enough
    /// to matter.
    pub schedule_resyncs: u64,
}

impl PacingStats {
    /// Refreshes accounted for: new frames plus repeats.
    pub fn refreshes(&self) -> u64 {
        self.frames_shown + self.frames_repeated
    }
}

/// Decides what a display shows at each refresh, from the session's rate
/// estimate.
///
/// Not thread-safe by design and not meant to be: it belongs to whichever
/// thread owns the window, is driven once per refresh, and holds at most
/// one frame of its own.
#[derive(Debug)]
pub struct DisplayPacer<T = VideoFrame> {
    /// The rate the SDP declared, as a frame period in nanoseconds — the
    /// schedule to keep until the estimator has measured a real one.
    /// `None` for a receiver configured without an SDP.
    nominal_period_ns: Option<u64>,
    /// The measured source period, once there is one.
    measured_period_ns: Option<u64>,
    /// When the next frame is due on screen. `None` before the first frame.
    next_due: Option<MediaTime>,
    /// The frame that will go up next, held out of the queue so the
    /// schedule — not the queue's contents — decides when it appears.
    pending: Option<T>,
    shown_anything: bool,
    /// The session keeps one frame in this many (MV-20), so a frame is due
    /// this many source periods after the last.
    stride: u32,
    stats: PacingStats,
}

impl<T> DisplayPacer<T> {
    /// A pacer for a stream whose SDP declared `frame_rate` (a zero
    /// numerator means it declared none).
    pub fn new(frame_rate: Rational) -> Self {
        let nominal_period_ns = (frame_rate.num > 0 && frame_rate.den > 0)
            .then(|| (NS_PER_SEC * f64::from(frame_rate.den) / f64::from(frame_rate.num)) as u64)
            .filter(|ns| *ns > 0);
        Self {
            nominal_period_ns,
            measured_period_ns: None,
            next_due: None,
            pending: None,
            shown_anything: false,
            stride: 1,
            stats: PacingStats::default(),
        }
    }

    /// The session keeps one frame in `stride` (MV-20): pace a frame every
    /// `stride` source periods. Without this a half-rate stream would read
    /// as a late frame every other refresh, and the schedule would fall
    /// behind the arrivals until it stopped smoothing anything.
    pub fn set_frame_stride(&mut self, stride: u32) {
        self.stride = stride.max(1);
    }

    /// Take the session's current rate estimate. Cheap enough to call
    /// every refresh, which is the intended use: the pacer then always
    /// paces against the best measurement available.
    pub fn update(&mut self, estimate: &RateEstimate) {
        if let Some(period) = estimate.source_period_ns {
            self.measured_period_ns = Some(period);
        }
    }

    /// The period the schedule is currently keeping, if any: the measured
    /// one when there is one, the declared one until then, and `None` for
    /// a stream where neither is known.
    pub fn period_ns(&self) -> Option<u64> {
        self.measured_period_ns
            .or(self.nominal_period_ns)
            .map(|period| period * u64::from(self.stride))
    }

    /// What has been shown, repeated and skipped.
    pub fn stats(&self) -> PacingStats {
        self.stats
    }

    /// Decide what to display at `now`, taking frames from `frames` as the
    /// schedule calls for them.
    ///
    /// `now` must come from the same timebase the session stamps arrivals
    /// with — the engine's clock — because the schedule is anchored to a
    /// frame's arrival.
    pub fn tick(&mut self, frames: &FrameReceiver<T>, now: MediaTime) -> Tick<T> {
        let Some(period_ns) = self.period_ns() else {
            return self.tick_unpaced(frames);
        };
        let period = period_ns as i64;

        // Read the queue's depth *before* taking anything out of it: the
        // question the relief valve asks is whether the session is one
        // frame away from evicting, and that is about what the session can
        // see, not about what this pacer has already picked up.
        let queue_full = frames.queued() >= frames.capacity();
        if self.pending.is_none() {
            self.pending = frames.try_recv();
        }
        if self.pending.is_none() {
            // Due or not, there is nothing to put up.
            return self.repeat_or_idle();
        }

        // The schedule starts at the first frame, deliberately one period
        // behind the arrivals: that gap is what absorbs jitter later.
        let mut due = *self
            .next_due
            .get_or_insert(MediaTime(now.0 + TARGET_DELAY_PERIODS * period));

        if now < due {
            // Not due. Ordinarily that is a repeat — but not if the queue
            // is full, because then the schedule is slow enough that the
            // session's next frame would evict one, and a frame dropped
            // for want of a consumer is *our* fault landing in its
            // counters. This is the relief valve, and it is the only place
            // queue occupancy decides anything.
            if !queue_full {
                return self.repeat_or_idle();
            }
            if let Some((newest, discarded)) = frames.try_recv_latest() {
                self.pending = Some(newest);
                self.stats.frames_skipped_pacing += discarded as u64 + 1;
            }
            // A schedule that has never shown a frame is not being
            // *re*-synchronised — it is starting. A viewer's session runs
            // while its window and GPU are still being built, so the queue
            // is routinely full by the first refresh; calling that a resync
            // would report a fault on every clean run. What it passed over
            // is still counted as skipped, because it really was.
            if self.shown_anything {
                self.stats.schedule_resyncs += 1;
            }
            due = now;
        } else {
            // Due, and a whole period late means the frame in hand should
            // already have been replaced: hand it back to the pool and take
            // the next, as many times as the backlog requires. Showing a
            // frame drains the queue by one on its own, so a full queue
            // needs no further help down this path.
            while now.0 - due.0 >= period {
                let Some(next) = frames.try_recv() else { break };
                self.pending = Some(next);
                self.stats.frames_skipped_pacing += 1;
                due = MediaTime(due.0 + period);
            }
        }

        let frame = self.pending.take().expect("checked above, never cleared");
        self.next_due = Some(MediaTime(due.0 + period));
        self.stats.frames_shown += 1;
        self.shown_anything = true;
        Tick::Show(frame)
    }

    /// No rate is known — neither declared nor measured — so there is no
    /// schedule to keep. Show the newest frame there is, which is what a
    /// display with no other information should do, and count what that
    /// passes over.
    fn tick_unpaced(&mut self, frames: &FrameReceiver<T>) -> Tick<T> {
        let pending = self.pending.take();
        match frames.try_recv_latest() {
            Some((newest, discarded)) => {
                self.stats.frames_skipped_pacing += discarded as u64 + u64::from(pending.is_some());
                self.stats.frames_shown += 1;
                self.shown_anything = true;
                Tick::Show(newest)
            }
            None => match pending {
                Some(frame) => {
                    self.stats.frames_shown += 1;
                    self.shown_anything = true;
                    Tick::Show(frame)
                }
                None => self.repeat_or_idle(),
            },
        }
    }

    fn repeat_or_idle(&mut self) -> Tick<T> {
        if self.shown_anything {
            self.stats.frames_repeated += 1;
            Tick::Repeat
        } else {
            Tick::Idle
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameIntegrity, FramePool, VideoFrame};
    use crate::queue::{channel, FrameSender};
    use crate::rate::RateState;
    use st2110_core::format::{Colorimetry, VideoFormat};

    /// A source of frames on a schedule of its own, so a test can run a
    /// sender and a display at deliberately different rates.
    struct Sender {
        tx: FrameSender,
        pool: FramePool,
        index: u64,
        rtp: u32,
        evictions: u64,
    }

    impl Sender {
        fn new(tx: FrameSender, frames: usize) -> Self {
            let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
            Self {
                tx,
                pool: FramePool::for_geometry(&format, 2, 2, frames).expect("a tiny pool"),
                index: 0,
                rtp: 0,
                evictions: 0,
            }
        }

        /// Deliver one frame stamped as arriving at `arrival`.
        fn send(&mut self, arrival: MediaTime) {
            let Some(data) = self.pool.acquire() else {
                panic!("the pool ran dry: something is holding frames it should have dropped");
            };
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
            self.index += 1;
            self.rtp = self.rtp.wrapping_add(1500);
            if self.tx.send(frame).dropped_a_frame() {
                self.evictions += 1;
            }
        }
    }

    fn pacer_at(fps: u32) -> DisplayPacer {
        DisplayPacer::new(Rational::new(fps, 1))
    }

    fn locked(period_ns: u64) -> RateEstimate {
        RateEstimate {
            state: RateState::Locked,
            source_period_ns: Some(period_ns),
            ..RateEstimate::default()
        }
    }

    /// One display refresh at `now`, with the sender delivering whatever
    /// is due first — the order a real system sees.
    struct Bench {
        pacer: DisplayPacer,
        sender: Sender,
        frames: FrameReceiver,
        source_period_ns: i64,
        display_period_ns: i64,
        next_arrival_ns: i64,
        now_ns: i64,
        max_queued: usize,
    }

    impl Bench {
        fn new(nominal_fps: u32, source_period_ns: i64, display_period_ns: i64) -> Self {
            let (tx, rx) = channel(3).expect("a valid queue");
            Self {
                pacer: pacer_at(nominal_fps),
                sender: Sender::new(tx, 6),
                frames: rx,
                source_period_ns,
                display_period_ns,
                next_arrival_ns: 0,
                now_ns: 0,
                max_queued: 0,
            }
        }

        fn run(&mut self, refreshes: usize) {
            for _ in 0..refreshes {
                while self.next_arrival_ns <= self.now_ns {
                    self.sender.send(MediaTime(self.next_arrival_ns));
                    self.next_arrival_ns += self.source_period_ns;
                }
                self.max_queued = self.max_queued.max(self.frames.queued());
                let _ = self.pacer.tick(&self.frames, MediaTime(self.now_ns));
                self.now_ns += self.display_period_ns;
            }
        }
    }

    /// MV-20: a session keeping one frame in two hands over a frame every
    /// two source periods, while the estimate still measures the stream's
    /// own period. Told the stride, the pacer shows every frame it is
    /// given on a smooth two-period cadence: nothing skipped, the schedule
    /// never thrown away.
    #[test]
    fn a_half_rate_stream_is_paced_every_second_period() {
        let period = 16_666_667;
        let mut bench = Bench::new(60, 2 * period, period);
        bench.pacer.update(&locked(period as u64));
        bench.pacer.set_frame_stride(2);
        bench.run(600);

        let stats = bench.pacer.stats();
        assert_eq!(stats.frames_skipped_pacing, 0, "{stats:?}");
        assert_eq!(stats.schedule_resyncs, 0, "{stats:?}");
        assert_eq!(bench.sender.evictions, 0);
        assert!(
            stats.frames_shown.abs_diff(300) <= 2,
            "one new frame every second refresh: {stats:?}"
        );
        assert_eq!(bench.pacer.period_ns(), Some(2 * period as u64));
    }

    /// A sender and a display in exact agreement: every refresh shows a
    /// new frame, and nothing is repeated or skipped.
    #[test]
    fn matched_rates_neither_repeat_nor_skip() {
        let period = 16_666_667;
        let mut bench = Bench::new(60, period, period);
        bench.pacer.update(&locked(period as u64));
        bench.run(600);

        let stats = bench.pacer.stats();
        assert_eq!(stats.frames_skipped_pacing, 0);
        assert_eq!(stats.schedule_resyncs, 0);
        assert_eq!(bench.sender.evictions, 0, "the session never had to evict");
        // One period of deliberate delay at the start is one repeat, and
        // the phase of the first arrival can cost one more.
        assert!(stats.frames_repeated <= 2, "{stats:?}");
        assert!(stats.frames_shown >= 598, "{stats:?}");
    }

    /// The mechanism, in miniature: a sender 10% slow must produce
    /// repeats and no skips, and one 10% fast the reverse. Exaggerated so
    /// the counts are checkable by hand rather than by simulation.
    #[test]
    fn a_slow_sender_repeats_and_a_fast_sender_skips() {
        let display = 16_666_667;

        let mut slow = Bench::new(60, display * 11 / 10, display);
        slow.pacer.update(&locked((display * 11 / 10) as u64));
        slow.run(600);
        let stats = slow.pacer.stats();
        assert_eq!(stats.frames_skipped_pacing, 0, "nothing to skip: {stats:?}");
        assert!(
            (stats.frames_repeated as i64 - 55).abs() <= 3,
            "10% slow over 600 refreshes is ~55 repeats, got {stats:?}"
        );

        let mut fast = Bench::new(60, display * 10 / 11, display);
        fast.pacer.update(&locked((display * 10 / 11) as u64));
        fast.run(600);
        let stats = fast.pacer.stats();
        assert!(
            (stats.frames_skipped_pacing as i64 - 60).abs() <= 4,
            "10% fast over 600 refreshes is ~60 skips, got {stats:?}"
        );
        assert_eq!(
            fast.sender.evictions, 0,
            "and the queue never overflowed: {stats:?}"
        );
    }

    /// The reason the schedule exists. A perfectly matched sender whose
    /// frames arrive with a few milliseconds of jitter must not produce
    /// repeat/skip pairs — that judder would be entirely the receiver's
    /// invention.
    #[test]
    fn arrival_jitter_alone_does_not_cause_repeats_or_skips() {
        let period = 16_666_667i64;
        let (tx, frames) = channel(3).expect("a valid queue");
        let mut sender = Sender::new(tx, 6);
        let mut pacer = pacer_at(60);
        pacer.update(&locked(period as u64));

        // Frame n is *sent* at n*period but *arrives* up to ±3 ms either
        // side of it — the shape ordinary network jitter has.
        let arrival_of = |n: i64| n * period + ((n % 5) - 2) * 1_500_000;
        let (mut now, mut next_frame) = (0i64, 0i64);
        for _ in 0..600 {
            while arrival_of(next_frame) <= now {
                sender.send(MediaTime(arrival_of(next_frame)));
                next_frame += 1;
            }
            let _ = pacer.tick(&frames, MediaTime(now));
            now += period;
        }
        let stats = pacer.stats();
        assert_eq!(
            stats.frames_skipped_pacing, 0,
            "jitter is not a rate difference: {stats:?}"
        );
        assert!(
            stats.frames_repeated <= 3,
            "one for the startup delay, not one per jittered frame: {stats:?}"
        );
    }

    /// With no declared rate and no estimate, the pacer does what M3-01's
    /// viewer did — newest frame wins — rather than invent a cadence.
    #[test]
    fn an_unknown_rate_falls_back_to_showing_the_newest_frame() {
        let (tx, frames) = channel(3).expect("a valid queue");
        let mut sender = Sender::new(tx, 6);
        let mut pacer = DisplayPacer::new(Rational::new(0, 1));
        assert_eq!(pacer.period_ns(), None);

        assert!(matches!(pacer.tick(&frames, MediaTime(0)), Tick::Idle));
        sender.send(MediaTime(0));
        sender.send(MediaTime(1));
        sender.send(MediaTime(2));
        let tick = pacer.tick(&frames, MediaTime(3));
        assert_eq!(tick.frame().expect("a frame").index, 2, "the newest");
        assert_eq!(pacer.stats().frames_skipped_pacing, 2);
        assert!(matches!(pacer.tick(&frames, MediaTime(4)), Tick::Repeat));
        assert_eq!(pacer.stats().frames_repeated, 1);
    }

    /// An estimate arriving later takes over from the declared rate.
    #[test]
    fn a_measured_period_replaces_the_declared_one() {
        let mut pacer = pacer_at(60);
        assert_eq!(pacer.period_ns(), Some(16_666_666));
        pacer.update(&RateEstimate::default());
        assert_eq!(
            pacer.period_ns(),
            Some(16_666_666),
            "an estimate with nothing in it changes nothing"
        );
        pacer.update(&locked(16_683_333));
        assert_eq!(pacer.period_ns(), Some(16_683_333));
    }

    /// The relief valve: a wildly wrong period must not make the session
    /// evict frames. Here the pacer is told the source runs at a tenth of
    /// its real rate, so without the valve the queue would overflow every
    /// few frames.
    #[test]
    fn a_full_queue_re_anchors_the_schedule_instead_of_letting_the_session_evict() {
        let display = 16_666_667;
        let mut bench = Bench::new(60, display, display);
        bench.pacer.update(&locked(display as u64 * 10));
        bench.run(600);

        let stats = bench.pacer.stats();
        assert!(stats.schedule_resyncs > 0, "the valve fired: {stats:?}");
        assert_eq!(
            bench.sender.evictions, 0,
            "and the session never had to drop a frame itself: {stats:?}"
        );
        assert!(bench.max_queued <= 3, "queued {}", bench.max_queued);
    }

    /// A display that starts after its session has been running finds the
    /// queue already full. That is a start, not a fault: the backlog is
    /// counted as skipped and nothing is reported as a resync.
    #[test]
    fn a_backlog_already_waiting_at_the_first_refresh_is_not_a_resync() {
        let (tx, frames) = channel(3).expect("a valid queue");
        let mut sender = Sender::new(tx, 6);
        let mut pacer = pacer_at(60);
        for n in 0..3 {
            sender.send(MediaTime(n * 16_666_667));
        }
        assert_eq!(frames.queued(), 3, "the queue was full before we looked");

        let tick = pacer.tick(&frames, MediaTime(50_000_000));
        assert_eq!(tick.frame().expect("the newest").index, 2);
        let stats = pacer.stats();
        assert_eq!(stats.schedule_resyncs, 0, "nothing to re-synchronise yet");
        assert_eq!(stats.frames_skipped_pacing, 2, "but the backlog is counted");
    }

    #[test]
    fn pacing_stats_account_for_every_refresh() {
        let stats = PacingStats {
            frames_shown: 100,
            frames_repeated: 5,
            frames_skipped_pacing: 2,
            schedule_resyncs: 0,
        };
        assert_eq!(stats.refreshes(), 105);
    }
}
