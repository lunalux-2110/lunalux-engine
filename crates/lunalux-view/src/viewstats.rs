//! What the overlay shows: the numbers a person watching a stream needs to
//! decide whether what they are looking at is right.
//!
//! Two rates, deliberately separate, because confusing them is how a
//! display problem gets blamed on a network:
//!
//! - **stream fps** comes from the frames' own RTP timestamps (90 kHz,
//!   frame-model.md: the wire's timestamps are the authority). It says what
//!   the *sender* is doing and does not move when the viewer stalls.
//! - **display fps** counts redraws. It says what this window is doing.
//!
//! And two kinds of loss, equally deliberately separate:
//!
//! - **index gaps** — jumps in `VideoFrame::index`, which frame-model.md
//!   put there precisely so a consumer sees its own drops without reading
//!   session stats. A gap means frames the session assembled never reached
//!   this viewer.
//! - **damaged frames** — `FrameIntegrity::Damaged`, meaning packets went
//!   missing on the wire. Their holes show the *previous* frame's pixels
//!   (ratified policy: pooled buffers are not cleared), so a damaged frame
//!   can look plausible; the indicator is the only thing that says
//!   otherwise, which is why it flashes rather than merely incrementing.

use std::time::{Duration, Instant};

use lunalux_stream::{DeliveredFrame, FrameIntegrity};
use st2110_core::VIDEO_RTP_CLOCK_HZ;

/// How long the damaged-frame indicator stays lit after the last damaged
/// frame. Long enough to notice at 60 fps, short enough that it goes out
/// while you watch a stream that has recovered.
const DAMAGE_FLASH: Duration = Duration::from_millis(600);

/// Frame periods the stream-rate estimate is taken over. About a third of
/// a second at 60 fps: long enough to be steady, short enough to react.
const RATE_WINDOW: usize = 20;

/// The longest per-frame RTP-timestamp step still treated as a frame
/// period: one second of the 90 kHz video clock. Anything longer is not a
/// frame rate — it is a discontinuity, and the two that matter here are a
/// looping replay wrapping back to the start of its capture and a receiver
/// resynchronising after a wild sequence jump. Including those is how an
/// overlay ends up claiming a 60 fps stream runs at 285 fps.
const MAX_FRAME_TICKS: u32 = VIDEO_RTP_CLOCK_HZ;

/// A rate measured by counting events against the clock.
#[derive(Debug, Clone)]
struct RateMeter {
    window_start: Instant,
    count: u32,
    rate: f64,
}

impl RateMeter {
    fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            count: 0,
            rate: 0.0,
        }
    }

    /// Count one event, republishing the rate once a second has passed.
    fn tick(&mut self, now: Instant) {
        self.count += 1;
        let elapsed = now.duration_since(self.window_start);
        if elapsed >= Duration::from_secs(1) {
            self.rate = self.count as f64 / elapsed.as_secs_f64();
            self.window_start = now;
            self.count = 0;
        }
    }

    /// `None` until a full window has been measured — better than showing a
    /// confident wrong number for the first second.
    fn rate(&self) -> Option<f64> {
        (self.rate > 0.0).then_some(self.rate)
    }
}

/// What getting one frame onto the GPU cost this thread, in CPU time.
///
/// The display path's per-frame work is a memcpy into a staging ring
/// (`Queue::write_buffer`) and then recording and submitting the compute
/// pass that unpacks it. Research 06 item 3 called this path "unmeasured";
/// it is measured here because it is the other half of what a multi-stream
/// viewer costs, and N streams multiply it by N.
///
/// Totals and a high-water mark rather than a histogram: the question is
/// "does this fit in a frame period, and how close does the worst one
/// come", and two counters answer it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UploadCost {
    /// Frames that went up the path — the divisor for the means below.
    pub frames: u64,
    /// Time inside `Queue::write_buffer`, summed.
    pub upload_ns: u64,
    /// The slowest single `write_buffer`.
    pub upload_max_ns: u64,
    /// Time recording and submitting the unpack pass, summed.
    pub dispatch_ns: u64,
    /// The slowest single record-and-submit.
    pub dispatch_max_ns: u64,
}

impl UploadCost {
    /// Mean nanoseconds in `write_buffer`, or `None` before a frame has
    /// gone up — a mean of nothing is not zero.
    pub fn mean_upload_ns(&self) -> Option<f64> {
        (self.frames > 0).then(|| self.upload_ns as f64 / self.frames as f64)
    }

    /// Mean nanoseconds recording and submitting the unpack pass.
    pub fn mean_dispatch_ns(&self) -> Option<f64> {
        (self.frames > 0).then(|| self.dispatch_ns as f64 / self.frames as f64)
    }

    /// Mean nanoseconds for the whole per-frame trip to the GPU.
    pub fn mean_total_ns(&self) -> Option<f64> {
        (self.frames > 0).then(|| (self.upload_ns + self.dispatch_ns) as f64 / self.frames as f64)
    }
}

/// What a stream is doing right now, judged from when frames last arrived.
/// Pure so it is testable without a window or a clock we do not control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalState {
    /// Nothing has ever been decoded: the "is this thing on?" state.
    NeverSeen,
    Live,
    /// Frames used to arrive and stopped: distinct from NeverSeen because
    /// the operator's next question is different ("what changed?" versus
    /// "is anything sending?").
    Lost,
}

/// How long with no frame counts as the signal being lost rather than the
/// display being between frames. Two seconds is >100 frame periods at any
/// rate this project sends, and short enough to notice at a bench.
pub const SIGNAL_LOST_AFTER: Duration = Duration::from_secs(2);

/// Everything the overlay reports about what has been received and shown.
///
/// `Clone` because the thread that keeps these is not the thread that
/// draws them (P-02): the render thread publishes a copy at the end of
/// each pass, and the window thread lays the overlay out from that rather
/// than reaching across for the live state.
#[derive(Debug, Clone)]
pub struct ViewStats {
    /// The last time a frame was actually shown to the texture (V-01).
    last_frame_at: Option<Instant>,
    geometry: Option<(u32, u32)>,
    frames_shown: u64,
    /// Frames the session assembled that this viewer never displayed,
    /// counted from jumps in `VideoFrame::index`.
    index_gaps: u64,
    /// The largest single jump, which distinguishes "one hiccup" from
    /// "chronically behind".
    largest_gap: u64,
    damaged_frames: u64,
    last_damage: Option<(Instant, u32)>,
    last_index: Option<u64>,
    last_integrity: Option<FrameIntegrity>,
    /// The previous frame's timestamp and index, for the next period.
    previous: Option<(u32, u64)>,
    /// Recent per-frame periods in 90 kHz ticks, for the stream-rate
    /// estimate. Fractional because a period is a timestamp gap divided by
    /// the number of frames that spanned it.
    recent_periods: Vec<f64>,
    display_rate: RateMeter,
    upload: UploadCost,
    started: Instant,
    /// The session keeps one frame in this many (MV-20), so a jump of this
    /// many in `index` is the stride working, not a frame missed.
    stride: u32,
}

impl ViewStats {
    /// When this view started waiting — the "waiting 12s" figure.
    pub fn started(&self) -> Instant {
        self.started
    }

    /// The last time a frame reached the screen, if one ever has.
    pub fn last_frame_at(&self) -> Option<Instant> {
        self.last_frame_at
    }

    /// NeverSeen, Live, or Lost — judged at `now`.
    pub fn signal(&self, now: Instant) -> SignalState {
        match self.last_frame_at {
            None => SignalState::NeverSeen,
            Some(at) if now.duration_since(at) > SIGNAL_LOST_AFTER => SignalState::Lost,
            Some(_) => SignalState::Live,
        }
    }

    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            last_frame_at: None,
            geometry: None,
            frames_shown: 0,
            index_gaps: 0,
            largest_gap: 0,
            damaged_frames: 0,
            last_damage: None,
            last_index: None,
            last_integrity: None,
            previous: None,
            recent_periods: Vec::with_capacity(RATE_WINDOW),
            display_rate: RateMeter::new(now),
            upload: UploadCost::default(),
            started: now,
            stride: 1,
        }
    }

    /// The session keeps one frame in `stride` (MV-20): the frames it
    /// skips on purpose are not frames this view missed.
    pub fn set_frame_stride(&mut self, stride: u32) {
        let stride = stride.max(1);
        if stride != self.stride {
            // The frame on either side of the change is a stride of its
            // own; neither is a gap.
            self.last_index = None;
            self.stride = stride;
        }
    }

    /// Record a frame that is about to be displayed.
    ///
    /// `skipped` is what `try_recv_latest` reported it discarded — frames
    /// that were queued and are now stale. Those are counted through the
    /// index gap below rather than separately: the gap is the honest total,
    /// however the frames were lost.
    pub fn record_frame(&mut self, frame: &impl DeliveredFrame, now: Instant) {
        self.geometry = Some((frame.width(), frame.height()));
        self.last_frame_at = Some(now);
        self.frames_shown += 1;
        self.last_integrity = Some(frame.integrity());

        if let Some(previous) = self.last_index {
            // `index` counts frames the session assembled, so a jump is
            // real loss between the session and this window — beyond the
            // stride, which is the session skipping frames on purpose.
            let gap = frame
                .index()
                .saturating_sub(previous)
                .saturating_sub(u64::from(self.stride));
            self.index_gaps += gap;
            self.largest_gap = self.largest_gap.max(gap);
        }
        self.last_index = Some(frame.index());

        if let FrameIntegrity::Damaged { missing_packets } = frame.integrity() {
            self.damaged_frames += 1;
            self.last_damage = Some((now, missing_packets));
        }

        // Periods, not endpoints, and *per assembled frame* rather than
        // per displayed frame. Two corrections, both necessary:
        //
        //   - The span from the oldest to the newest timestamp is only a
        //     rate if nothing discontinuous happened in between, and with
        //     a looping replay something does.
        //   - This viewer takes the newest queued frame and drops the rest
        //     (`try_recv_latest`), so consecutive frames it *sees* are
        //     often several frames apart on the wire. Dividing the
        //     timestamp gap by the `index` gap recovers what the sender is
        //     doing, which is what "stream fps" claims to report. Without
        //     it, a viewer showing every third frame of a 30 fps stream
        //     confidently reports 10 fps — and blames the sender.
        if let Some((previous_rtp, previous_index)) = self.previous {
            let ticks = frame.rtp_time().wrapping_sub(previous_rtp) as f64;
            let frames = frame.index().saturating_sub(previous_index) as f64;
            if frames > 0.0 {
                let period = ticks / frames;
                if period > 0.0 && period <= MAX_FRAME_TICKS as f64 {
                    if self.recent_periods.len() == RATE_WINDOW {
                        self.recent_periods.remove(0);
                    }
                    self.recent_periods.push(period);
                }
            }
        }
        self.previous = Some((frame.rtp_time(), frame.index()));
    }

    /// Record that the window redrew.
    pub fn record_redraw(&mut self, now: Instant) {
        self.display_rate.tick(now);
    }

    /// Record what one frame's trip to the GPU cost: the `write_buffer`
    /// memcpy, then recording and submitting the unpack pass.
    pub fn record_upload(&mut self, upload: Duration, dispatch: Duration) {
        let (upload, dispatch) = (upload.as_nanos() as u64, dispatch.as_nanos() as u64);
        self.upload.frames += 1;
        self.upload.upload_ns += upload;
        self.upload.upload_max_ns = self.upload.upload_max_ns.max(upload);
        self.upload.dispatch_ns += dispatch;
        self.upload.dispatch_max_ns = self.upload.dispatch_max_ns.max(dispatch);
    }

    /// What this stream's frames have cost to put on the GPU.
    pub fn upload(&self) -> UploadCost {
        self.upload
    }

    pub fn geometry(&self) -> Option<(u32, u32)> {
        self.geometry
    }

    pub fn frames_shown(&self) -> u64 {
        self.frames_shown
    }

    pub fn index_gaps(&self) -> u64 {
        self.index_gaps
    }

    pub fn largest_gap(&self) -> u64 {
        self.largest_gap
    }

    pub fn damaged_frames(&self) -> u64 {
        self.damaged_frames
    }

    pub fn last_integrity(&self) -> Option<FrameIntegrity> {
        self.last_integrity
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Redraws per second, or `None` in the first second.
    pub fn display_fps(&self) -> Option<f64> {
        self.display_rate.rate()
    }

    /// The sender's frame rate, from the frames' own RTP timestamps.
    ///
    /// The *median* recent frame period, not the mean: a median ignores an
    /// outlier entirely, so one long gap — a stall, a frame the viewer
    /// missed — moves the reading not at all, while a genuine rate change
    /// moves it as soon as it is the common case. Periods that are not
    /// frame periods at all (see [`MAX_FRAME_TICKS`]) never enter the
    /// window.
    ///
    /// `None` until at least one period has been seen, and `None` for a
    /// stream whose timestamps do not advance — a still frame repeated at
    /// one timestamp is not a rate. The 90 kHz clock wraps every ~13 hours
    /// and `wrapping_sub` keeps that from reading as a 13-hour period.
    pub fn stream_fps(&self) -> Option<f64> {
        if self.recent_periods.is_empty() {
            return None;
        }
        let mut periods = self.recent_periods.clone();
        periods.sort_by(f64::total_cmp);
        let median = periods[periods.len() / 2];
        Some(VIDEO_RTP_CLOCK_HZ as f64 / median)
    }

    /// Whether the damaged-frame indicator should be lit right now, and
    /// how many packets the frame that lit it was missing.
    ///
    /// Zero missing packets is *not* "fine" (frame-model.md: it means the
    /// marker packet went missing, so nothing proves the pixels are whole),
    /// which is why this returns the count rather than a boolean the caller
    /// might treat as a severity.
    pub fn damage_flash(&self, now: Instant) -> Option<u32> {
        let (at, missing) = self.last_damage?;
        (now.duration_since(at) < DAMAGE_FLASH).then_some(missing)
    }
}

impl Default for ViewStats {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_net::BufferPool;
    use lunalux_stream::VideoFrame;
    use lunalux_timebase::MediaTime;
    use st2110_core::format::{Colorimetry, VideoFormat};

    fn frame(
        pool: &BufferPool,
        index: u64,
        rtp_time: u32,
        integrity: FrameIntegrity,
    ) -> VideoFrame {
        let mut data = pool.acquire().expect("the pool has room");
        data.set_len(20);
        VideoFrame {
            format: VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            width: 4,
            height: 2,
            // ADR 0025: a frame's bytes are host memory *or* a surface, so
            // a pooled buffer says which it is. The real paths get this
            // from `FramePool::acquire`; this helper skips the frame pool
            // because all it needs is twenty bytes with a length.
            data: lunalux_stream::FrameBuf::from_host(data),
            rtp_time,
            arrival: MediaTime(0),
            integrity,
            index,
        }
    }

    fn pool() -> BufferPool {
        BufferPool::new(8, 20).expect("a valid pool")
    }

    #[test]
    fn a_jump_in_frame_index_is_counted_as_the_viewers_own_drop() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        for (index, rtp) in [(0u64, 0u32), (1, 1500), (5, 7500), (6, 9000)] {
            stats.record_frame(&frame(&pool, index, rtp, FrameIntegrity::Complete), now);
        }
        assert_eq!(stats.frames_shown(), 4);
        // 2, 3 and 4 never reached the window.
        assert_eq!(stats.index_gaps(), 3);
        assert_eq!(stats.largest_gap(), 3);
        assert_eq!(stats.damaged_frames(), 0);
    }

    /// MV-20: at half rate the session hands over frames 0, 2, 4…; that
    /// is the stride, not a frame the window missed, and the stream still
    /// reads at its own rate.
    #[test]
    fn a_half_rate_stream_is_neither_a_drop_nor_half_a_stream() {
        let pool = pool();
        let mut stats = ViewStats::new();
        stats.set_frame_stride(2);
        let now = Instant::now();
        for i in 0..10u32 {
            let index = 2 * u64::from(i);
            stats.record_frame(
                &frame(&pool, index, 2 * i * 1500, FrameIntegrity::Complete),
                now,
            );
        }
        // One really missed: index 20 never came, 22 did.
        stats.record_frame(&frame(&pool, 22, 22 * 1500, FrameIntegrity::Complete), now);
        assert_eq!(stats.index_gaps(), 2, "frames 20 and 21, not the stride");
        let fps = stats.stream_fps().expect("a rate");
        assert!(
            (fps - 60.0).abs() < 1e-9,
            "the stream's rate, not what is kept: {fps}"
        );
    }

    #[test]
    fn the_stream_rate_comes_from_the_frames_own_timestamps() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        assert_eq!(stats.stream_fps(), None, "one frame is not a rate");
        // 1500 ticks of a 90 kHz clock is exactly 60 fps.
        for i in 0..10u32 {
            stats.record_frame(
                &frame(&pool, i as u64, i * 1500, FrameIntegrity::Complete),
                now,
            );
        }
        let fps = stats.stream_fps().expect("ten frames is a rate");
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
    }

    #[test]
    fn a_wrapping_rtp_clock_does_not_read_as_a_stalled_stream() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        // Straddle the 32-bit wrap: the 90 kHz clock wraps every ~13 hours.
        let base = u32::MAX - 3000;
        for i in 0..5u32 {
            stats.record_frame(
                &frame(
                    &pool,
                    i as u64,
                    base.wrapping_add(i * 1500),
                    FrameIntegrity::Complete,
                ),
                now,
            );
        }
        let fps = stats.stream_fps().expect("five frames is a rate");
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
    }

    #[test]
    fn a_still_frame_repeated_at_one_timestamp_is_not_a_rate() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        for i in 0..5u64 {
            stats.record_frame(&frame(&pool, i, 90_000, FrameIntegrity::Complete), now);
        }
        assert_eq!(stats.stream_fps(), None);
    }

    #[test]
    fn a_looping_replay_still_reads_as_the_rate_it_was_captured_at() {
        // A five-frame capture played round and round: every sixth frame
        // wraps the RTP timestamp back to the start. Averaging endpoints
        // over a window that straddles those seams is how this reported
        // 285 fps for a 60 fps capture; the median of real frame periods
        // does not care.
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        for i in 0..60u64 {
            let rtp = (i % 5) as u32 * 1500;
            stats.record_frame(&frame(&pool, i, rtp, FrameIntegrity::Complete), now);
        }
        let fps = stats.stream_fps().expect("plenty of frames");
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
    }

    #[test]
    fn frames_this_viewer_skipped_do_not_slow_the_reported_stream_rate() {
        // A 60 fps stream where the viewer only looks at every third
        // frame — exactly what `try_recv_latest` does when the display
        // cannot keep up. The sender is still running at 60.
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        for step in 0..20u64 {
            let index = step * 3;
            let rtp = index as u32 * 1500;
            stats.record_frame(&frame(&pool, index, rtp, FrameIntegrity::Complete), now);
        }
        let fps = stats.stream_fps().expect("plenty of frames");
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
        assert_eq!(stats.index_gaps(), 38, "and the skipping is still reported");
    }

    #[test]
    fn one_long_stall_does_not_move_the_reported_rate() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        let mut rtp = 0u32;
        for i in 0..30u64 {
            // One frame arrives a third of a second late, the rest at 60.
            rtp = rtp.wrapping_add(if i == 15 { 30_000 } else { 1500 });
            stats.record_frame(&frame(&pool, i, rtp, FrameIntegrity::Complete), now);
        }
        let fps = stats.stream_fps().expect("plenty of frames");
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
    }

    #[test]
    fn the_damage_indicator_lights_and_then_goes_out() {
        let pool = pool();
        let mut stats = ViewStats::new();
        let now = Instant::now();
        stats.record_frame(&frame(&pool, 0, 0, FrameIntegrity::Complete), now);
        assert_eq!(stats.damage_flash(now), None);

        // A marker-loss frame: zero missing packets, and never "fine".
        stats.record_frame(
            &frame(
                &pool,
                1,
                1500,
                FrameIntegrity::Damaged { missing_packets: 0 },
            ),
            now,
        );
        assert_eq!(stats.damage_flash(now), Some(0), "lit, missing count zero");
        assert_eq!(stats.damaged_frames(), 1);
        assert_eq!(
            stats.damage_flash(now + DAMAGE_FLASH),
            None,
            "and it goes out again once the stream recovers"
        );
    }
}

#[cfg(test)]
mod signal_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_stream_that_never_showed_a_frame_is_never_seen_not_lost() {
        let stats = ViewStats::new();
        assert_eq!(stats.signal(Instant::now()), SignalState::NeverSeen);
    }

    #[test]
    fn a_recent_frame_is_live_and_an_old_one_is_lost() {
        let mut stats = ViewStats::new();
        let now = Instant::now();
        stats.record_redraw(now);
        // record_frame needs a VideoFrame; poke the field via the same
        // path the tests above use... keep it honest: use record_frame's
        // own effect through a helper is heavier than the claim needs, so
        // this asserts the boundary arithmetic directly.
        stats.last_frame_at = Some(now);
        assert_eq!(
            stats.signal(now + Duration::from_millis(500)),
            SignalState::Live
        );
        assert_eq!(
            stats.signal(now + SIGNAL_LOST_AFTER + Duration::from_millis(1)),
            SignalState::Lost,
            "past the threshold is lost, not live"
        );
    }
}
