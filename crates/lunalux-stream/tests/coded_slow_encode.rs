//! **MV-25's claim: a frame the encode cannot get out in time takes the
//! next slot, whole and on time, and is counted.**
//!
//! ```text
//!   producer, 57 fps ──▶ CodedSender, 60 fps ──▶ null codec, 5 ms an encode ──▶ lo0
//!   (just in time: its phase                                                    │
//!    against the slots drifts)                  RTP timestamps of each frame ◀──┘
//! ```
//!
//! The wall hands its frames over on the display's clock, not the
//! sender's, so their lead to the slot they go out in drifts. At some
//! phase it is shorter than the encode, and before MV-25 those frames'
//! first packets were queued after they were due (LX-14: 683 of 17,926 on
//! the-brain in five minutes). Here a producer a little slower than the
//! grid sweeps its phase through a whole period several times, against an
//! encode made slow on purpose (`ENCODE_DELAY_ENV`). Every frame's packets
//! must be queued before they are due, the frames moved must be counted,
//! and the wire must agree: every slot between the first frame and the
//! last is a frame, a deferred slot or a skipped one.
//!
//! The same slow encode behind a producer that queues ahead is never
//! deferred: the rule costs nothing to a producer that gives it lead.
//!
//! # A loaded machine (TEST-06)
//!
//! The rule moves a frame whose lead is short of the slowest *recent*
//! encode plus a margin. It cannot foresee an encode the scheduler holds
//! up for longer than that, and nothing should: that is the machine, not
//! the slot choice. Beside two rebuilding worktrees (load 85–100) on
//! the-brain, where a test's threads get no real-time priority, every run
//! had one or two frames late or a frame evicted at hand-over.
//!
//! So the just-in-time producer is also a witness. It sleeps to a deadline
//! every frame, in the same scheduling class as the sender, and counts
//! each wake more than [`STRETCH`] late. A late or evicted frame is
//! allowed only up to that count. On a machine that kept time the count is
//! 0 and so is the bound, exactly as before; without the rule MV-25
//! measured 40 of 144 frames late with nothing stretched. The producer
//! that queues ahead is held to the same: it is deferred only if it was
//! held up long enough to let its queue run dry.
//!
//! A test binary of its own because the delay is an environment variable
//! the whole process reads.

mod support;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedSenderConfig, CodedSenderStatsSnapshot, Delivery, Engine, HandOverSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 60;
/// Ticks of the 90 kHz RTP clock a frame.
const TICKS_A_FRAME: u32 = 90_000 / RATE;
/// Longer than the-brain's PyroWave 1080p mean (2.3 ms), under half a
/// period: the rule's working range.
const ENCODE_MS: u64 = 5;
/// The producer's rate. Its phase against the 60 fps grid moves 0.88 ms a
/// frame, so a run crosses the encode's lead about three times a second.
const PRODUCER_FPS: f64 = 57.0;
const RUN: Duration = Duration::from_millis(2500);
/// A wake later than this is the machine stretching a thread. The
/// product's `LEAD_MARGIN`: the slack the rule itself allows above the
/// slowest recent encode.
const STRETCH: Duration = Duration::from_micros(500);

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

/// What a run left behind: the sender's counters, its hand-over record,
/// and the RTP timestamp of every frame the wire carried.
struct Run {
    stats: CodedSenderStatsSnapshot,
    handover: HandOverSnapshot,
    submitted: u64,
    /// Frames the sender replaced at hand-over because it was still a
    /// whole frame behind.
    evicted: u64,
    /// The producer's wakes more than [`STRETCH`] past their deadline.
    stretched: u64,
    timestamps: BTreeSet<u32>,
}

/// Run a sender for [`RUN`] with a producer that either hands each frame
/// over on its own clock (`just_in_time`) or keeps one queued ahead.
fn run(plugin: &CodecPlugin, just_in_time: bool) -> Run {
    let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a listener binds");
    listener
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("a read timeout");
    let port = listener.local_addr().expect("its address").port();
    let stop = Arc::new(AtomicBool::new(false));
    let timestamps = Arc::new(Mutex::new(BTreeSet::new()));
    let listening = {
        let (stop, timestamps) = (Arc::clone(&stop), Arc::clone(&timestamps));
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Acquire) {
                let Ok(len) = listener.recv(&mut buf) else {
                    continue;
                };
                if let Ok(packet) = st2110_core::rtp::parse(&buf[..len]) {
                    if packet.header.marker {
                        timestamps.lock().unwrap().insert(packet.header.timestamp);
                    }
                }
            }
        })
    };

    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "coded slow encode".to_string();
    // The RTP timeline counted from zero, so a slot's index is its
    // timestamp over the ticks a frame and never wraps in a run.
    config.rtp_offset = 0;
    config.rtp_from_clock = false;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, plugin)
        .expect("a compressed sender starts");

    let row = WIDTH as usize / PGROUP_PIXELS * PGROUP_BYTES;
    let began = Instant::now();
    let mut submitted = 0u64;
    let mut evicted = 0u64;
    let mut stretched = 0u64;
    while began.elapsed() < RUN {
        if just_in_time {
            let due = began + Duration::from_secs_f64(submitted as f64 / PRODUCER_FPS);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
            if Instant::now().saturating_duration_since(due) > STRETCH {
                stretched += 1;
            }
        } else {
            while sender.queued() >= 1 && began.elapsed() < RUN {
                let nap = Duration::from_micros(500);
                let asleep = Instant::now();
                thread::sleep(nap);
                if asleep.elapsed() > nap + STRETCH {
                    stretched += 1;
                }
            }
        }
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        for (i, byte) in buf[..row * HEIGHT as usize].iter_mut().enumerate() {
            *byte = (i as u64).wrapping_add(submitted * 31) as u8;
        }
        match sender.submit(buf) {
            Delivery::Queued => {}
            Delivery::EvictedOldest => evicted += 1,
            Delivery::NoConsumer => panic!("the sender stopped taking frames at {submitted}"),
        }
        submitted += 1;
    }
    // The last frame's packets leave across its period.
    thread::sleep(Duration::from_millis(100));
    let stats = sender.stats();
    let handover = sender.handover();
    engine.shutdown();
    stop.store(true, Ordering::Release);
    let _ = listening.join();
    let timestamps = std::mem::take(&mut *timestamps.lock().unwrap());
    Run {
        stats,
        handover,
        submitted,
        evicted,
        stretched,
        timestamps,
    }
}

fn line(run: &Run) -> String {
    format!(
        "submitted {} ({} evicted, {} producer wakes stretched past {:?}), sent {}, deferred {}, \
         skipped {}, on the wire {}; {}; {:?}",
        run.submitted,
        run.evicted,
        run.stretched,
        STRETCH,
        run.stats.frames_sent,
        run.stats.slots_deferred,
        run.stats.slots_skipped,
        run.timestamps.len(),
        run.handover.line(),
        run.stats.tx,
    )
}

#[test]
fn a_frame_the_encode_cannot_make_takes_the_next_slot_whole() {
    let (_dir, plugin) = null_codec();
    let run = run(&plugin, true);
    let s = &run.stats;
    let said = line(&run);
    println!("just in time: {said}");

    // The slow encode was real, and frames were moved because of it.
    assert!(
        s.encode.mean_ns >= Duration::from_millis(ENCODE_MS).as_nanos() as u64,
        "{said}"
    );
    assert!(
        s.slots_deferred >= 2,
        "the phase crossed the encode: {said}"
    );

    // Every frame's packets were queued before they were due: none handed
    // to the pacer late, first packet or last, and none evicted — except
    // as many as the machine was seen stretching a thread (TEST-06, the
    // module docs). Idle, that is none.
    assert!(
        run.handover.frames_first_late + run.evicted <= run.stretched,
        "first packet late or evicted on more frames than the machine stretched: {said}"
    );
    assert!(
        run.handover.frames_last_late + run.evicted <= run.stretched,
        "last packet late or evicted on more frames than the machine stretched: {said}"
    );
    assert_eq!(s.frames_dropped_queue_full, run.evicted, "{said}");
    let otherwise = CodedSenderStatsSnapshot {
        frames_dropped_queue_full: 0,
        ..*s
    };
    assert!(!otherwise.has_unexplained_drops(), "{said}");
    assert_eq!(s.frames_sent, run.handover.frames, "{said}");

    // The wire agrees with the counters: every slot from the first frame
    // to the last carried a frame or was counted as moved or skipped.
    let first = *run.timestamps.first().expect("frames on the wire");
    let last = *run.timestamps.last().expect("frames on the wire");
    assert_eq!(first, 0, "the first frame went out in slot 0: {said}");
    assert!(
        run.timestamps.iter().all(|t| t % TICKS_A_FRAME == 0),
        "every frame's timestamp is a slot's: {said}"
    );
    let slots = u64::from((last - first) / TICKS_A_FRAME) + 1;
    assert_eq!(run.timestamps.len() as u64, s.frames_sent, "{said}");
    assert_eq!(
        slots,
        s.frames_sent + s.slots_deferred + s.slots_skipped,
        "every slot is a frame, a deferral or a skip: {said}"
    );
}

#[test]
fn a_producer_that_queues_ahead_is_never_deferred() {
    let (_dir, plugin) = null_codec();
    let run = run(&plugin, false);
    let s = &run.stats;
    let said = line(&run);
    println!("queued ahead: {said}");

    assert!(s.frames_sent >= 100, "{said}");
    // A frame queued ahead has a period in hand, unless the producer was
    // held up long enough to let the queue run dry: allowed only as often
    // as the machine was seen stretching it (TEST-06). Idle, never.
    assert!(
        s.slots_deferred + run.handover.frames_first_late + run.evicted <= run.stretched,
        "deferred, late or evicted on more frames than the machine stretched: {said}"
    );
    assert!(
        run.handover.frames_last_late <= run.stretched,
        "last packet late on more frames than the machine stretched: {said}"
    );
}
