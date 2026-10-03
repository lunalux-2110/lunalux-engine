//! **LAT-03's claim: a live take keeps a live producer's picture on time
//! after the producer stalls; a queued take carries the stall's backlog for
//! the rest of the run.**
//!
//! ```text
//!   producer, 60 fps on its own clock ──▶ sender, 60 fps ──▶ lo0
//!   stalls 40 ms once, then hands over
//!   the frames it owes all at once
//! ```
//!
//! A host that stalls and catches up — OBS's video thread does both, LAT-02
//! measured it — hands a sender several frames at once. A queued take
//! sends every one of them, one a slot, and after that each frame waits in
//! the queue for the ones ahead of it: nothing between two equal rates
//! drains a backlog. LAT-02 found 0.8–3.3 frames of it in OBS's output, set
//! by whatever the start-up left. A live take sends the newest and drops
//! the rest, counted, so the stall costs frames and not latency.
//!
//! The figure compared is LAT-02's stages 5 and 6 — how long a frame
//! waited in the sender's queue plus how long before its slot it was taken
//! — over the frames after the stall has settled. The two takes must
//! differ by more than a frame period, always.
//!
//! # On a shared machine
//!
//! A live take's figure is where its grid puts the producer's frames — a
//! few milliseconds before their slot — **when the producer is punctual**.
//! A producer whose frames come later than the room the grid left is sent
//! a slot later on purpose (`LivePhase`), a frame period more, because
//! the alternative is a frame lost at every late one. At load 15 on
//! prawnstar this file's producer, real-time thread and all, landed frames
//! up to 7 ms late. So the live figure's own bound is judged only when the
//! producer kept its time to within [`PUNCTUAL`]; otherwise the run says
//! what it saw and how late the producer was, and only the contrast is
//! asserted.
//!
//! The coded half runs the null codec with a 2 ms encode
//! (`ENCODE_DELAY_ENV`), so its take carries an encode; it is a test binary
//! of its own because that delay is an environment variable the whole
//! process reads.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedSenderConfig, Delivery, Engine, FrameBuf, HandOverSnapshot, SenderConfig, TakeMode,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 60;
const PERIOD_MS: f64 = 1000.0 / RATE as f64;
/// Frames before the stall, and after it.
const BEFORE: u64 = 30;
const AFTER: u64 = 60;
/// How long the producer stalls, once: two and a bit periods.
const STALL: Duration = Duration::from_millis(40);
/// Frames after the stall before measuring, so its own frames are not in
/// the figure.
const SETTLE: u64 = 10;
const ENCODE_MS: u64 = 2;
/// Deep enough for the stall's catch-up, so nothing is evicted at hand-over
/// and what each take does with the frames is the whole story.
const FRAMES_QUEUED: usize = 3;
/// How late the producer may hand a frame over (outside the stall) for a
/// live take's figure to be judged against its bound.
const PUNCTUAL: Duration = Duration::from_millis(2);

/// Either kind of sender, behind the four calls a producer makes.
trait Producer {
    fn acquire(&self) -> Option<FrameBuf>;
    fn submit(&self, frame: FrameBuf) -> Delivery;
    fn handover(&self) -> HandOverSnapshot;
}

impl Producer for lunalux_stream::Sender {
    fn acquire(&self) -> Option<FrameBuf> {
        lunalux_stream::Sender::acquire(self)
    }
    fn submit(&self, frame: FrameBuf) -> Delivery {
        lunalux_stream::Sender::submit(self, frame)
    }
    fn handover(&self) -> HandOverSnapshot {
        lunalux_stream::Sender::handover(self)
    }
}

impl Producer for lunalux_stream::CodedSender {
    fn acquire(&self) -> Option<FrameBuf> {
        lunalux_stream::CodedSender::acquire(self)
    }
    fn submit(&self, frame: FrameBuf) -> Delivery {
        lunalux_stream::CodedSender::submit(self, frame)
    }
    fn handover(&self) -> HandOverSnapshot {
        lunalux_stream::CodedSender::handover(self)
    }
}

/// What a run measured: stages 5 and 6 after the stall (ms), the frames a
/// take passed over, and the latest the producer handed a frame over.
struct Run {
    figure_ms: f64,
    superseded: u64,
    producer_late: Duration,
}

/// Stages 5 and 6 over the frames between two hand-over snapshots, ms.
fn stages_5_and_6_ms(from: &HandOverSnapshot, to: &HandOverSnapshot) -> f64 {
    let frames = to.frames.saturating_sub(from.frames).max(1);
    let ns = to.queued_ns_total.saturating_sub(from.queued_ns_total)
        + to.lead_ns_total.saturating_sub(from.lead_ns_total);
    ns as f64 / frames as f64 / 1e6
}

/// Wait for `due` the way a render loop does: sleep most of the way, spin
/// the last millisecond. A test thread's sleep alone lands a millisecond or
/// more late at random, which is a producer no live take should be judged
/// against — its frames would land on both sides of any moment.
fn on_time(due: Instant) {
    if let Some(wait) = due
        .checked_duration_since(Instant::now())
        .and_then(|left| left.checked_sub(Duration::from_millis(1)))
    {
        thread::sleep(wait);
    }
    while Instant::now() < due {
        std::hint::spin_loop();
    }
}

/// Hand frames over at 60 fps on the producer's own clock, stalling once
/// and then handing over every frame it owes at once; the stages 5 and 6
/// figure after the stall settled.
fn produce(sender: &dyn Producer) -> (f64, Duration) {
    // A render thread is a real-time one; this producer is held to the
    // same standard, so the test judges the sender rather than the
    // scheduler's treatment of an ordinary test thread.
    let _ = lunalux_net::reserve_realtime(1_000_000, 200_000);
    let began = Instant::now();
    let mut settled = None;
    let mut producer_late = Duration::ZERO;
    for number in 0..BEFORE + AFTER {
        if number == BEFORE {
            thread::sleep(STALL);
        }
        let due = began + Duration::from_secs_f64(number as f64 / RATE as f64);
        on_time(due);
        let mut frame = loop {
            if let Some(frame) = sender.acquire() {
                break frame;
            }
            thread::sleep(Duration::from_micros(200));
        };
        frame.fill(number as u8);
        let _ = sender.submit(frame);
        // The stall's own frames are late by design.
        if number > BEFORE + 3 {
            producer_late = producer_late.max(Instant::now().saturating_duration_since(due));
        }
        if number == BEFORE + SETTLE {
            settled = Some(sender.handover());
        }
    }
    thread::sleep(Duration::from_millis(60));
    (
        stages_5_and_6_ms(&settled.expect("the run settled"), &sender.handover()),
        producer_late,
    )
}

fn sink() -> (UdpSocket, u16) {
    let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a sink binds");
    let port = sink.local_addr().expect("its address").port();
    (sink, port)
}

/// The raw sender, one run per take: stages 5 and 6 after the stall, and
/// the frames the take passed over.
fn raw(take: TakeMode) -> Run {
    let (_sink, port) = sink();
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("sendable")
    .with_name("live take")
    .with_rtcp_port(None)
    .with_frame_buffers(FRAMES_QUEUED + 2, FRAMES_QUEUED)
    .with_take(take);
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine.add_sender(config).expect("a sender starts");
    let (figure_ms, producer_late) = produce(&sender);
    let stats = sender.stats();
    println!(
        "raw {take:?}: stages 5+6 {figure_ms:.2} ms after the stall, producer late by up to \
         {producer_late:?}; {stats:?}"
    );
    assert!(
        !stats.has_unexplained_drops(),
        "a live take's passing over is not a drop: {stats:?}"
    );
    engine.shutdown();
    Run {
        figure_ms,
        superseded: stats.frames_superseded,
        producer_late,
    }
}

fn null_codec() -> (support::CodecDir, CodecPlugin) {
    std::env::set_var(lunalux_codec_null::ENCODE_DELAY_ENV, ENCODE_MS.to_string());
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    (dir, plugin)
}

/// The coded sender, one run per take.
fn coded(plugin: &CodecPlugin, take: TakeMode) -> Run {
    let (_sink, port) = sink();
    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration")
    .with_take(take);
    config.frame_pool_frames = FRAMES_QUEUED + 2;
    config.frame_queue_capacity = FRAMES_QUEUED;
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, plugin)
        .expect("a compressed sender starts");
    let (figure_ms, producer_late) = produce(&sender);
    let stats = sender.stats();
    println!(
        "coded {take:?}: stages 5+6 {figure_ms:.2} ms after the stall, producer late by up to \
         {producer_late:?}; {stats:?}"
    );
    assert!(!stats.has_unexplained_drops(), "{stats:?}");
    engine.shutdown();
    Run {
        figure_ms,
        superseded: stats.frames_superseded,
        producer_late,
    }
}

/// The contrast both senders must show. `bound_ms` is where a live take's
/// grid puts the producer's frames: the startup lead and the room before
/// their slot for an uncompressed sender (8 ms), half a period more for a
/// compressed one, whose lead MV-25 lets grow to half a period.
fn judge(kind: &str, bound_ms: f64, live: Run, queued: Run) {
    assert!(
        live.superseded >= 1,
        "{kind}: the frames the stall left were passed over and counted"
    );
    assert_eq!(
        queued.superseded, 0,
        "{kind}: a queued take passes nothing over"
    );
    assert!(
        queued.figure_ms > PERIOD_MS,
        "{kind}: a queued take carries the stall's backlog (a control for this test), here \
         {:.2} ms",
        queued.figure_ms
    );
    assert!(
        live.figure_ms + PERIOD_MS < queued.figure_ms,
        "{kind}: a live take sheds at least a frame of the stall's backlog: {:.2} ms live \
         against {:.2} ms queued",
        live.figure_ms,
        queued.figure_ms
    );
    if live.producer_late > PUNCTUAL {
        println!(
            "{kind}: NOT JUDGED against {bound_ms:.1} ms: the producer handed a frame over \
             {:?} late, past the room a live take's grid leaves",
            live.producer_late
        );
        return;
    }
    assert!(
        live.figure_ms < bound_ms,
        "{kind}: a live take keeps a frame under {bound_ms:.1} ms from hand-over to its slot \
         after a stall, here {:.2} ms",
        live.figure_ms
    );
}

#[test]
fn a_live_raw_sender_sheds_a_stalls_backlog_and_a_queued_one_keeps_it() {
    judge(
        "raw",
        // The startup lead and the room (2 + 6 ms since OBS-20), and some.
        10.0,
        raw(TakeMode::Live),
        raw(TakeMode::Queued),
    );
}

#[test]
fn a_live_coded_sender_sheds_a_stalls_backlog_and_a_queued_one_keeps_it() {
    let (_dir, plugin) = null_codec();
    judge(
        "coded",
        PERIOD_MS,
        coded(&plugin, TakeMode::Live),
        coded(&plugin, TakeMode::Queued),
    );
}
