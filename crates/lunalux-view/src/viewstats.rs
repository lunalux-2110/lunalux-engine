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

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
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
///
/// Only [`Live`](Self::Live) shows a picture (MV-23). The other two look
/// the same on screen — black, NO SIGNAL — and differ only in the words
/// beneath.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SignalState {
    /// Nothing has ever been decoded: the "is this thing on?" state.
    #[default]
    NeverSeen,
    Live,
    /// Frames used to arrive and stopped: distinct from NeverSeen because
    /// the operator's next question is different ("what changed?" versus
    /// "is anything sending?").
    Lost,
}

/// The shortest a picture outlives its last frame (MV-23).
///
/// **A picture with no new frame goes black at once.** An engineer
/// switches from the wall, and a frozen picture looks like a working
/// source. "At once" is this or [`NO_PICTURE_PERIODS`] frame periods,
/// whichever is longer: a floor, so a fast stream's arrivals jittering by
/// a frame or two do not flash it.
///
/// This is the *display's* rule and nobody else's. The receiver report
/// (N-13, `lunalux-node-service`'s `NO_SIGNAL_AFTER`) keeps two seconds:
/// reports go out once a second, so Connections cannot say "no signal"
/// faster than that, and a report must not flap on one late second. The
/// run log's stream watch (`lunalux_log::SIGNAL_LOST_AFTER`) keeps
/// two seconds for the same reason. The screen does not wait for either.
pub const NO_PICTURE_FLOOR: Duration = Duration::from_millis(100);

/// Frame periods with no new frame before a picture goes black (MV-23):
/// a sender that skips one frame now and then leaves a gap of two, and
/// must never flash the tile. The period is the one the tile is *shown*
/// at — at half rate (MV-20) a 60 fps stream is a 30 fps tile.
pub const NO_PICTURE_PERIODS: u32 = 3;

/// How long a picture may go without a new frame and still be shown
/// (MV-23): [`NO_PICTURE_PERIODS`] of `shown_period`, never less than
/// [`NO_PICTURE_FLOOR`]. `None` — a rate nobody has said or measured — is
/// the floor.
pub fn no_picture_after(shown_period: Option<Duration>) -> Duration {
    shown_period.map_or(NO_PICTURE_FLOOR, |period| {
        (period * NO_PICTURE_PERIODS).max(NO_PICTURE_FLOOR)
    })
}

/// One frame at `num`/`den` frames a second, in whole nanoseconds — so a
/// 60 fps tile at half rate is three 33.3 ms periods that do not round
/// past the floor.
fn frame_period(num: u32, den: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 * u64::from(den) / u64::from(num))
}

/// The furthest a shown picture may lag the frames arriving behind it and
/// still be shown (MV-23).
///
/// The rule is about frames *arriving*: a window whose pass came late — a
/// render stall, measured at ~115 ms on prawnstar in a 45 s run — has a
/// stream that is fine and a picture that is one pass behind, and flashing
/// that tile black would be the display blaming the source. But a tile
/// whose frames keep arriving and never reach the screen (a frame that
/// cannot be uploaded) must not keep its last picture up either: past
/// this, it is a frozen picture, and it goes black like any other.
pub const PICTURE_MAY_LAG_ARRIVALS: Duration = Duration::from_secs(1);

/// [`ViewStats::signal`] on plain values. `since_shown` is how long since
/// a frame last reached the screen — `None` before the first — and
/// `since_arrived` how long since the session last delivered a whole
/// frame, `None` if it never has.
pub fn signal_of(
    since_shown: Option<Duration>,
    since_arrived: Option<Duration>,
    shown_period: Option<Duration>,
) -> SignalState {
    let Some(shown) = since_shown else {
        return SignalState::NeverSeen;
    };
    let freshest = since_arrived.map_or(shown, |arrived| arrived.min(shown));
    if freshest > no_picture_after(shown_period) || shown > PICTURE_MAY_LAG_ARRIVALS {
        SignalState::Lost
    } else {
        SignalState::Live
    }
}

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
    /// The frame period the stream's description declared (MV-23).
    declared_period: Option<Duration>,
    /// The session's count of frames it delivered, as last seen, and when
    /// that count last moved (MV-23): when a frame last *arrived*, which
    /// is what the rule is about, whether or not this pass showed it.
    assembled: Option<u64>,
    last_arrival_at: Option<Instant>,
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

    /// NeverSeen, Live, or Lost — judged at `now`, by the display's rule
    /// ([`no_picture_after`]). Only Live shows a picture.
    pub fn signal(&self, now: Instant) -> SignalState {
        signal_of(
            self.last_frame_at
                .map(|at| now.saturating_duration_since(at)),
            self.last_arrival_at
                .map(|at| now.saturating_duration_since(at)),
            self.shown_period(),
        )
    }

    /// Note the session's count of delivered frames
    /// (`SessionStatsSnapshot::frames_assembled`) at `now` (MV-23): if it
    /// moved, a whole, showable frame arrived. Frames withheld for their
    /// raster (MV-16) and frames skipped for half rate (MV-20) are not in
    /// that count, so neither keeps a picture up.
    pub fn record_arrivals(&mut self, assembled: u64, now: Instant) {
        if self.assembled.is_none_or(|seen| assembled > seen) && assembled > 0 {
            self.last_arrival_at = Some(now);
        }
        self.assembled = Some(assembled);
    }

    /// When the session last delivered a frame, as [`record_arrivals`]
    /// (Self::record_arrivals) saw it.
    pub fn last_arrival_at(&self) -> Option<Instant> {
        self.last_arrival_at
    }

    /// Say what rate the stream's description declared (MV-23): the tile's
    /// frame period before a frame has measured one.
    pub fn set_declared_rate(&mut self, rate: lunalux_sdp::model::Rational) {
        self.declared_period =
            (rate.num > 0 && rate.den > 0).then(|| frame_period(rate.num, rate.den));
    }

    /// How often this tile is meant to get a new picture: the stream's
    /// frame period times the stride (MV-20). The declared period, or the
    /// measured one when the sender is slower than it said — a sender at
    /// 25 fps behind a 60 fps description must not flash — and `None` when
    /// there is neither.
    pub fn shown_period(&self) -> Option<Duration> {
        let measured = self
            .stream_fps()
            .filter(|fps| *fps > 0.0)
            .map(|fps| Duration::from_secs_f64(1.0 / fps));
        let period = match (self.declared_period, measured) {
            (Some(declared), Some(measured)) => Some(declared.max(measured)),
            (declared, measured) => declared.or(measured),
        };
        period.map(|period| period * self.stride)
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
            declared_period: None,
            assembled: None,
            last_arrival_at: None,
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

/// What a stream's picture did on screen, kept for the receiver's report
/// (TOOL-09): how often it went black after showing, for how long, and
/// how often that was the screen's fault rather than the stream's.
///
/// The owner's rule: "we cant lie to the user. if we're dropping frames
/// we need to drop frames" — and then say so where an engineer can look
/// afterwards. MV-23 already blacks a tile a tenth of a second after its
/// last frame; this counts each time it does, by that same verdict, so the
/// Events table and the tile can never disagree about a dropout.
///
/// Written by the render thread on every pass ([`PictureLedger::observe`],
/// whether or not the run log is on: an operator reads Events after the
/// fact), read by whichever thread sends the receiver's report
/// ([`PictureLedger::snapshot`]). Atomics, so neither waits for the other
/// and a pass allocates nothing.
#[derive(Debug)]
pub struct PictureLedger {
    /// Times the picture went from showing to black.
    dropouts: AtomicU64,
    /// Of those, the times frames were still arriving: the screen fell
    /// behind (a busy machine, a stalled GPU), not the stream.
    not_drawn: AtomicU64,
    /// Black time across dropouts that have ended, in milliseconds.
    black_ms: AtomicU64,
    /// When the current dropout began, as nanoseconds after `epoch`;
    /// [`NOT_BLACK`] when the picture is showing.
    black_since_ns: AtomicU64,
    /// The verdict the last pass gave, as [`signal_code`] writes it.
    last: AtomicU8,
    epoch: Instant,
}

/// What [`PictureLedger::snapshot`] reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PictureCount {
    pub dropouts: u64,
    pub not_drawn: u64,
    /// Across the dropouts that have ended.
    pub black_ms: u64,
    /// How long the current one has lasted, while the picture is black.
    pub black_now: Option<Duration>,
}

const NOT_BLACK: u64 = u64::MAX;

fn signal_code(signal: SignalState) -> u8 {
    match signal {
        SignalState::NeverSeen => 0,
        SignalState::Live => 1,
        SignalState::Lost => 2,
    }
}

impl Default for PictureLedger {
    fn default() -> Self {
        PictureLedger {
            dropouts: AtomicU64::new(0),
            not_drawn: AtomicU64::new(0),
            black_ms: AtomicU64::new(0),
            black_since_ns: AtomicU64::new(NOT_BLACK),
            last: AtomicU8::new(signal_code(SignalState::NeverSeen)),
            epoch: Instant::now(),
        }
    }
}

impl PictureLedger {
    /// This pass's verdict on the picture. `arrivals_fresh` is whether a
    /// frame had arrived within the screen's own no-picture time, which is
    /// what tells "nothing came" from "it came and was not drawn".
    ///
    /// One writer — the render thread — so a load and a store are enough.
    pub fn observe(&self, signal: SignalState, arrivals_fresh: bool, now: Instant) {
        let was = self.last.load(Ordering::Relaxed);
        let is = signal_code(signal);
        if was == is {
            return;
        }
        self.last.store(is, Ordering::Relaxed);
        let at_ns = u64::try_from(now.saturating_duration_since(self.epoch).as_nanos())
            .unwrap_or(NOT_BLACK - 1);
        if was == signal_code(SignalState::Live) && signal == SignalState::Lost {
            if arrivals_fresh {
                self.not_drawn.fetch_add(1, Ordering::Relaxed);
            }
            self.black_since_ns.store(at_ns, Ordering::Relaxed);
            // Last, so a reader that sees the count also sees the start.
            self.dropouts.fetch_add(1, Ordering::Release);
        } else if signal == SignalState::Live {
            let since = self.black_since_ns.swap(NOT_BLACK, Ordering::Relaxed);
            if since != NOT_BLACK {
                let ms = at_ns.saturating_sub(since) / 1_000_000;
                self.black_ms.fetch_add(ms, Ordering::Release);
            }
        }
    }

    /// The totals as of `now`.
    pub fn snapshot(&self, now: Instant) -> PictureCount {
        let dropouts = self.dropouts.load(Ordering::Acquire);
        let black_ms = self.black_ms.load(Ordering::Acquire);
        let since = self.black_since_ns.load(Ordering::Relaxed);
        let black_now = (since != NOT_BLACK).then(|| {
            let at = self.epoch + Duration::from_nanos(since);
            now.saturating_duration_since(at)
        });
        PictureCount {
            dropouts,
            not_drawn: self.not_drawn.load(Ordering::Relaxed),
            black_ms,
            black_now,
        }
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

    fn period(num: u32, den: u32) -> Duration {
        frame_period(num, den)
    }

    /// MV-23: the rates the brief names, each with a sender that skips one
    /// frame now and then. The gap a skip leaves — two frame periods, plus
    /// a window pass of lateness (a vsync at 60 Hz) — is live; a stream
    /// that has stopped is black before 0.15 s at 60 fps and never later
    /// than three periods at any rate.
    #[test]
    fn a_skipped_frame_is_live_and_a_stopped_stream_is_black_at_every_rate() {
        let vsync = period(60, 1);
        for (name, num, den) in [
            ("60", 60, 1),
            ("59.94", 60_000, 1001),
            ("30", 30, 1),
            ("25", 25, 1),
        ] {
            let frame = period(num, den);
            let skipped = 2 * frame + vsync;
            assert_eq!(
                signal_of(Some(skipped), Some(skipped), Some(frame)),
                SignalState::Live,
                "{name} fps: one skipped frame must not flash the tile"
            );
            let stopped = no_picture_after(Some(frame)) + Duration::from_millis(1);
            assert_eq!(
                signal_of(Some(stopped), Some(stopped), Some(frame)),
                SignalState::Lost,
                "{name} fps"
            );
            assert!(
                no_picture_after(Some(frame)) <= (3 * frame).max(NO_PICTURE_FLOOR),
                "{name} fps: black within three periods or the floor"
            );
        }
        assert!(
            no_picture_after(Some(period(60, 1))) < Duration::from_millis(150),
            "the acceptance's 0.15 s at 60 fps"
        );
        assert_eq!(no_picture_after(Some(period(60, 1))), NO_PICTURE_FLOOR);
        assert_eq!(no_picture_after(Some(period(25, 1))), 3 * period(25, 1));
    }

    /// Nothing ever shown is no signal, whatever the rate, and looks the
    /// same as lost: neither is Live, and only Live shows a picture.
    #[test]
    fn never_seen_is_no_signal_at_every_rate() {
        for shown in [None, Some(period(60, 1)), Some(period(25, 1))] {
            assert_eq!(signal_of(None, None, shown), SignalState::NeverSeen);
        }
        assert_eq!(
            no_picture_after(None),
            NO_PICTURE_FLOOR,
            "no rate at all is the floor"
        );
    }

    /// MV-20: at half rate a tile's period is two of the stream's, so a
    /// 60 fps stream is a 30 fps tile — 100 ms — and a 25 fps one is a
    /// 12.5 fps tile, 240 ms.
    #[test]
    fn half_rate_doubles_the_period_the_rule_counts() {
        let mut stats = ViewStats::new();
        stats.set_declared_rate(lunalux_sdp::model::Rational::new(60, 1));
        assert_eq!(stats.shown_period(), Some(period(60, 1)));
        stats.set_frame_stride(2);
        assert_eq!(stats.shown_period(), Some(2 * period(60, 1)));
        assert_eq!(
            no_picture_after(stats.shown_period()),
            Duration::from_millis(100)
        );

        stats.set_declared_rate(lunalux_sdp::model::Rational::new(25, 1));
        let tile = stats.shown_period();
        assert_eq!(no_picture_after(tile), Duration::from_millis(240));
        // A kept frame skipped at half rate: four stream periods and a
        // window pass late, still live.
        let skipped = 2 * tile.unwrap() + period(25, 1);
        assert_eq!(
            signal_of(Some(skipped), Some(skipped), tile),
            SignalState::Live
        );
    }

    /// The 45 s run's flash: the window's pass came 115 ms late and the
    /// pacer held its frame one more pass, so nothing had been *shown* for
    /// longer than the rule while frames kept arriving. That is live.
    #[test]
    fn a_late_window_pass_is_not_a_lost_stream() {
        let frame = period(60, 1);
        let late = Duration::from_millis(119);
        assert_eq!(
            signal_of(Some(late), Some(Duration::from_millis(3)), Some(frame)),
            SignalState::Live
        );
        assert_eq!(
            signal_of(Some(late), Some(late), Some(frame)),
            SignalState::Lost,
            "and nothing arriving either is lost"
        );
    }

    /// Frames arriving that never reach the screen do not keep the last
    /// picture up for ever: that would be a frozen picture.
    #[test]
    fn arrivals_cannot_keep_a_frozen_picture_up() {
        let frame = period(60, 1);
        let fresh = Some(Duration::from_millis(5));
        assert_eq!(
            signal_of(Some(PICTURE_MAY_LAG_ARRIVALS), fresh, Some(frame)),
            SignalState::Live
        );
        assert_eq!(
            signal_of(
                Some(PICTURE_MAY_LAG_ARRIVALS + Duration::from_millis(1)),
                fresh,
                Some(frame)
            ),
            SignalState::Lost
        );
        assert_eq!(
            signal_of(None, fresh, Some(frame)),
            SignalState::NeverSeen,
            "arrivals never shown are not a picture"
        );
    }

    /// Only a count that moves is an arrival: a stopped stream's count
    /// standing still is not.
    #[test]
    fn an_arrival_is_the_delivered_count_moving() {
        let mut stats = ViewStats::new();
        stats.set_declared_rate(lunalux_sdp::model::Rational::new(60, 1));
        let t0 = Instant::now();
        stats.last_frame_at = Some(t0);
        stats.record_arrivals(10, t0);
        assert_eq!(stats.last_arrival_at(), Some(t0));
        let later = t0 + Duration::from_millis(50);
        stats.record_arrivals(10, later);
        assert_eq!(stats.last_arrival_at(), Some(t0), "no new frame");
        stats.record_arrivals(11, later);
        assert_eq!(stats.last_arrival_at(), Some(later));
        // Shown 150 ms ago, arrived 100 ms ago: live on the arrival.
        let now = t0 + Duration::from_millis(150);
        assert_eq!(stats.signal(now), SignalState::Live);
        assert_eq!(
            stats.signal(later + NO_PICTURE_FLOOR + Duration::from_millis(1)),
            SignalState::Lost
        );
    }

    #[test]
    fn a_description_with_no_rate_is_the_floor() {
        let mut stats = ViewStats::new();
        stats.set_declared_rate(lunalux_sdp::model::Rational::new(0, 1));
        assert_eq!(stats.shown_period(), None);
        assert_eq!(no_picture_after(stats.shown_period()), NO_PICTURE_FLOOR);
    }

    #[test]
    fn a_recent_frame_is_live_and_an_old_one_is_lost() {
        let mut stats = ViewStats::new();
        stats.set_declared_rate(lunalux_sdp::model::Rational::new(60, 1));
        let now = Instant::now();
        // The boundary arithmetic directly: record_frame needs a pooled
        // VideoFrame, which is heavier than the claim needs.
        stats.last_frame_at = Some(now);
        assert_eq!(
            stats.signal(now + Duration::from_millis(50)),
            SignalState::Live
        );
        assert_eq!(
            stats.signal(now + NO_PICTURE_FLOOR + Duration::from_millis(1)),
            SignalState::Lost,
            "past the threshold is lost, not live — and a tenth of a second, \
             not two"
        );
    }
}

#[cfg(test)]
mod picture_tests {
    use super::*;

    /// TOOL-09: a picture that showed, went black for 1 s and came back is
    /// one dropout of a second; one that never showed is none; a dropout
    /// while frames still arrived is the screen's, and one in progress
    /// says how long so far.
    #[test]
    fn the_ledger_counts_each_time_the_picture_went_black() {
        let ledger = PictureLedger::default();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        ledger.observe(SignalState::NeverSeen, false, ms(0));
        assert_eq!(
            ledger.snapshot(ms(10)),
            PictureCount::default(),
            "never seen is not a dropout"
        );
        ledger.observe(SignalState::Live, true, ms(100));
        ledger.observe(SignalState::Live, true, ms(116));
        ledger.observe(SignalState::Lost, false, ms(1_000));
        let during = ledger.snapshot(ms(1_500));
        assert_eq!(during.dropouts, 1);
        assert_eq!(during.black_now, Some(Duration::from_millis(500)));
        ledger.observe(SignalState::Lost, false, ms(1_600));
        ledger.observe(SignalState::Live, true, ms(2_000));
        let after = ledger.snapshot(ms(2_100));
        assert_eq!(
            after,
            PictureCount {
                dropouts: 1,
                not_drawn: 0,
                black_ms: 1_000,
                black_now: None
            }
        );
        // Frames kept arriving: the screen fell behind.
        ledger.observe(SignalState::Lost, true, ms(3_000));
        ledger.observe(SignalState::Live, true, ms(3_120));
        let both = ledger.snapshot(ms(3_200));
        assert_eq!(
            (both.dropouts, both.not_drawn, both.black_ms),
            (2, 1, 1_120)
        );
    }
}
