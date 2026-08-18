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

use lunalux_stream::{FrameIntegrity, VideoFrame};
use st2110_core::VIDEO_RTP_CLOCK_HZ;

/// How long the damaged-frame indicator stays lit after the last damaged
/// frame. Long enough to notice at 60 fps, short enough that it goes out
/// while you watch a stream that has recovered.
const DAMAGE_FLASH: Duration = Duration::from_millis(600);

/// Frames the stream-rate estimate averages over. About a third of a
/// second at 60 fps: long enough to be steady, short enough to react.
const RATE_WINDOW: usize = 20;

/// A rate measured by counting events against the clock.
#[derive(Debug)]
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

/// Everything the overlay reports about what has been received and shown.
#[derive(Debug)]
pub struct ViewStats {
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
    /// Recent frames' RTP timestamps, for the stream-rate estimate.
    recent_rtp: Vec<u32>,
    display_rate: RateMeter,
    started: Instant,
}

impl ViewStats {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            geometry: None,
            frames_shown: 0,
            index_gaps: 0,
            largest_gap: 0,
            damaged_frames: 0,
            last_damage: None,
            last_index: None,
            last_integrity: None,
            recent_rtp: Vec::with_capacity(RATE_WINDOW),
            display_rate: RateMeter::new(now),
            started: now,
        }
    }

    /// Record a frame that is about to be displayed.
    ///
    /// `skipped` is what `try_recv_latest` reported it discarded — frames
    /// that were queued and are now stale. Those are counted through the
    /// index gap below rather than separately: the gap is the honest total,
    /// however the frames were lost.
    pub fn record_frame(&mut self, frame: &VideoFrame, now: Instant) {
        self.geometry = Some((frame.width, frame.height));
        self.frames_shown += 1;
        self.last_integrity = Some(frame.integrity);

        if let Some(previous) = self.last_index {
            // `index` counts frames the session assembled, so a jump is
            // real loss between the session and this window.
            let gap = frame.index.saturating_sub(previous).saturating_sub(1);
            self.index_gaps += gap;
            self.largest_gap = self.largest_gap.max(gap);
        }
        self.last_index = Some(frame.index);

        if let FrameIntegrity::Damaged { missing_packets } = frame.integrity {
            self.damaged_frames += 1;
            self.last_damage = Some((now, missing_packets));
        }

        if self.recent_rtp.len() == RATE_WINDOW {
            self.recent_rtp.remove(0);
        }
        self.recent_rtp.push(frame.rtp_time);
    }

    /// Record that the window redrew.
    pub fn record_redraw(&mut self, now: Instant) {
        self.display_rate.tick(now);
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
    /// `None` until enough frames have arrived, and `None` for a stream
    /// whose timestamps do not advance (a still frame repeated at the same
    /// timestamp is not a rate). Wrapping is handled by `wrapping_sub`: the
    /// 90 kHz clock wraps every ~13 hours and a wrap must not read as a
    /// 13-hour frame period.
    pub fn stream_fps(&self) -> Option<f64> {
        let first = *self.recent_rtp.first()?;
        let last = *self.recent_rtp.last()?;
        let frames = self.recent_rtp.len() as u32;
        if frames < 2 {
            return None;
        }
        let ticks = last.wrapping_sub(first);
        if ticks == 0 {
            return None;
        }
        Some((frames - 1) as f64 * VIDEO_RTP_CLOCK_HZ as f64 / ticks as f64)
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
            data,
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
