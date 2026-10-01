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
    while began.elapsed() < RUN {
        if just_in_time {
            let due = began + Duration::from_secs_f64(submitted as f64 / PRODUCER_FPS);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
        } else {
            while sender.queued() >= 1 && began.elapsed() < RUN {
                thread::sleep(Duration::from_micros(500));
            }
        }
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        for (i, byte) in buf[..row * HEIGHT as usize].iter_mut().enumerate() {
            *byte = (i as u64).wrapping_add(submitted * 31) as u8;
        }
        assert_eq!(sender.submit(buf), Delivery::Queued, "frame {submitted}");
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
        timestamps,
    }
}

fn line(run: &Run) -> String {
    format!(
        "submitted {}, sent {}, deferred {}, skipped {}, on the wire {}; {}; {:?}",
        run.submitted,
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
    // to the pacer late, first packet or last.
    assert_eq!(run.handover.frames_first_late, 0, "{said}");
    assert_eq!(run.handover.frames_last_late, 0, "{said}");
    assert!(!s.has_unexplained_drops(), "{said}");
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
    assert_eq!(s.slots_deferred, 0, "{said}");
    assert_eq!(run.handover.frames_first_late, 0, "{said}");
    assert_eq!(run.handover.frames_last_late, 0, "{said}");
}
