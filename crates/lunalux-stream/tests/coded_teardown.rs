//! **MV-26's claim: an engine stops every compressed receiver before it
//! destroys any decoder.**
//!
//! ```text
//!   tile A ──▶ session ──▶ decode ──▶ destroy (300 ms, the GPU lock's stand-in)
//!   tile B ──▶ session ──▶ decode ──▶ destroy
//!                ▲
//!                └─ still receiving while A's decoder goes?
//! ```
//!
//! Destroying a Vulkan decoder takes the process's GPU lock and stalls every
//! other decoder still working. LX-15 measured it at a 12-tile wall's close:
//! 23 decodes over 20 ms in its last 0.1 s, because the tiles were stopped
//! one at a time and each went on receiving and decoding through the
//! teardown of the ones before it. Here the null codec's `destroy` sleeps
//! (`DESTROY_DELAY_ENV`) and two tiles are fed a stream that outlasts the
//! test; each source counts the packets its session takes. Stopped in turn,
//! tile B would take ~30 frames' worth more during A's destroy. Stopped
//! together, it takes none.
//!
//! A test binary of its own because the delay is an environment variable
//! the whole process reads.

mod support;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedReceiverConfig, CodedSenderConfig, Delivery, Engine, FrameReceiver, PacketSource,
    SessionId,
};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 60;
/// A stream long enough to still be arriving when the engine shuts down.
const FRAMES: u64 = 120;
const FRAME_GAP: Duration = Duration::from_millis(10);
const DESTROY_MS: u64 = 300;
/// How long both tiles run before the engine shuts down.
const RUNNING: Duration = Duration::from_millis(250);

/// A real compressed sender's first `FRAMES` frames, as datagrams with the
/// frame each belongs to, plus its SDP — `coded_warm_decoder`'s capture.
fn capture(plugin: &CodecPlugin) -> (String, Vec<(u64, Vec<u8>)>) {
    let port = free_port();
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .expect("the capture socket binds");
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("a read timeout");

    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "coded teardown".to_string();

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, plugin)
        .expect("a compressed sender starts");
    let sdp = sender.sdp();

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let producer = thread::spawn(move || {
        let row = WIDTH as usize / PGROUP_PIXELS * PGROUP_BYTES;
        let mut phase = 0u64;
        while !producer_stop.load(Ordering::Acquire) {
            let Some(mut buf) = sender.acquire() else {
                thread::sleep(Duration::from_micros(200));
                continue;
            };
            for (i, byte) in buf[..row * HEIGHT as usize].iter_mut().enumerate() {
                *byte = (i as u64).wrapping_mul(7).wrapping_add(phase * 31) as u8;
            }
            if sender.submit(buf) == Delivery::NoConsumer {
                break;
            }
            phase += 1;
            while sender.queued() >= 2 && !producer_stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_micros(200));
            }
        }
    });

    let mut datagrams = Vec::new();
    let mut frames_seen = 0u64;
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(20);
    while frames_seen < FRAMES && Instant::now() < deadline {
        let Ok(len) = socket.recv(&mut buf) else {
            continue;
        };
        datagrams.push((frames_seen, buf[..len].to_vec()));
        if st2110_core::rtp::parse(&buf[..len]).is_ok_and(|p| p.header.marker) {
            frames_seen += 1;
        }
    }
    stop.store(true, Ordering::Release);
    let _ = producer.join();
    engine.shutdown();
    assert_eq!(frames_seen, FRAMES, "the sender did not keep up");
    (sdp, datagrams)
}

/// Hands frame `k`'s packets over `k × FRAME_GAP` after it is opened, and
/// counts every packet its session takes.
struct Paced {
    packets: VecDeque<(u64, RxPacket)>,
    opened: Arc<Mutex<Option<Instant>>>,
    taken: Arc<AtomicU64>,
}

impl PacketSource for Paced {
    fn try_recv(&mut self) -> Option<RxPacket> {
        let opened = (*self.opened.lock().unwrap())?;
        let (frame, _) = self.packets.front()?;
        if opened.elapsed() < FRAME_GAP * *frame as u32 {
            return None;
        }
        self.taken.fetch_add(1, Ordering::Relaxed);
        self.packets.pop_front().map(|(_, packet)| packet)
    }
    fn is_running(&self) -> bool {
        self.opened.lock().unwrap().is_none() || !self.packets.is_empty()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot::default()
    }
    fn queued(&self) -> usize {
        self.packets.len()
    }
}

fn paced(
    datagrams: &[(u64, Vec<u8>)],
    opened: &Arc<Mutex<Option<Instant>>>,
) -> (Paced, Arc<AtomicU64>) {
    let pool = BufferPool::new(datagrams.len(), 2048).expect("one buffer per datagram");
    let packets = datagrams
        .iter()
        .enumerate()
        .map(|(index, (frame, datagram))| {
            let mut data = pool.acquire().expect("one buffer per datagram");
            data.fill_mut()[..datagram.len()].copy_from_slice(datagram);
            data.set_len(datagram.len());
            let packet = RxPacket {
                data,
                rx_time: MediaTime(index as i64 * 100_000),
                flow: FlowId(0),
            };
            (*frame, packet)
        })
        .collect();
    let taken = Arc::new(AtomicU64::new(0));
    let source = Paced {
        packets,
        opened: Arc::clone(opened),
        taken: Arc::clone(&taken),
    };
    (source, taken)
}

/// Two compressed tiles of one engine, both mid-stream, their decoders
/// slow to destroy.
struct Wall {
    engine: Engine,
    /// The staged plugin's directory: dropped after the engine, whose
    /// decoders borrow the dylib in it.
    dir: support::CodecDir,
    ids: Vec<SessionId>,
    taken: Vec<Arc<AtomicU64>>,
    queues: Vec<FrameReceiver>,
    datagrams: u64,
    packets_a_frame: u64,
}

fn two_tiles_running() -> Wall {
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    // Set before anything is destroyed and never unset: the tests of this
    // binary may run at once, and every destroy here is meant to be slow.
    std::env::set_var(
        lunalux_codec_null::DESTROY_DELAY_ENV,
        DESTROY_MS.to_string(),
    );
    let (sdp, datagrams) = capture(&plugin);

    let parsed = lunalux_sdp::parse(&sdp).expect("the sender's SDP parses");
    let config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let opened = Arc::new(Mutex::new(None));
    let (mut ids, mut taken, mut queues) = (Vec::new(), Vec::new(), Vec::new());
    for flow in 0..2u16 {
        let (source, count) = paced(&datagrams, &opened);
        let receiver = engine
            .add_coded_receiver_with_source(config.clone(), source, FlowId(flow), &plugin)
            .expect("a compressed session starts");
        ids.push(receiver.id());
        taken.push(count);
        queues.push(receiver.into_frames());
    }

    *opened.lock().unwrap() = Some(Instant::now());
    let until = Instant::now() + RUNNING;
    while Instant::now() < until {
        for queue in &queues {
            while queue.try_recv().is_some() {}
        }
        thread::sleep(Duration::from_millis(2));
    }
    Wall {
        engine,
        dir,
        ids,
        taken,
        queues,
        datagrams: datagrams.len() as u64,
        packets_a_frame: datagrams.len() as u64 / FRAMES,
    }
}

/// Keep collecting what the tiles deliver while `work` runs, so a full
/// queue never holds a session up.
fn draining<T>(queues: Vec<FrameReceiver>, work: impl FnOnce() -> T) -> T {
    let stop = Arc::new(AtomicBool::new(false));
    let drain = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                for queue in &queues {
                    while queue.try_recv().is_some() {}
                }
                thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let out = work();
    stop.store(true, Ordering::Release);
    let _ = drain.join();
    out
}

#[test]
fn no_tile_is_still_receiving_while_another_tiles_decoder_is_destroyed() {
    let Wall {
        mut engine,
        dir,
        taken,
        queues,
        datagrams,
        packets_a_frame,
        ..
    } = two_tiles_running();

    // Both tiles are mid-stream. The second one's count when the shutdown
    // starts, and when it ends.
    let before = taken[1].load(Ordering::Relaxed);
    let took = draining(queues, || {
        let began = Instant::now();
        engine.shutdown();
        began.elapsed()
    });
    let during = taken[1].load(Ordering::Relaxed) - before;
    drop(engine);
    drop(dir);

    // The seam fired: both decoders took their delay going.
    assert!(
        took >= Duration::from_millis(2 * DESTROY_MS),
        "the shutdown took {took:?}: the destroy delay never fired, so nothing here is measured"
    );
    assert!(
        before > 0 && taken[1].load(Ordering::Relaxed) < datagrams,
        "tile B was not mid-stream when the engine shut down ({before} of {datagrams} packets taken)"
    );
    // A session finishes the packets of the frame it is in; more than a
    // frame's worth is a tile still receiving through a decoder's teardown.
    assert!(
        during <= packets_a_frame * 2,
        "tile B took {during} packets ({:.1} frames) after the shutdown began — still receiving \
         while tile A's decoder was destroyed",
        during as f64 / packets_a_frame.max(1) as f64
    );
}

/// **A window's tiles stop decoding before its GPU state goes** (MV-26):
/// `stop_receiving` stops every tile at once and destroys nothing; the
/// decoders go later, with the engine.
#[test]
fn stopping_the_tiles_receiving_destroys_no_decoder() {
    let Wall {
        mut engine,
        dir,
        ids,
        taken,
        queues,
        datagrams,
        packets_a_frame,
    } = two_tiles_running();

    let at_stop: Vec<u64> = taken.iter().map(|t| t.load(Ordering::Relaxed)).collect();
    let (stopping, idle, shutting) = draining(queues, || {
        let began = Instant::now();
        engine.stop_receiving(&ids);
        let stopping = began.elapsed();
        let idle: Vec<u64> = taken.iter().map(|t| t.load(Ordering::Relaxed)).collect();
        thread::sleep(Duration::from_millis(150));
        let began = Instant::now();
        engine.shutdown();
        (stopping, idle, began.elapsed())
    });
    let after: Vec<u64> = taken.iter().map(|t| t.load(Ordering::Relaxed)).collect();
    drop(engine);
    drop(dir);

    assert!(
        at_stop.iter().all(|&n| n > 0 && n < datagrams),
        "both tiles mid-stream when told to stop: {at_stop:?} of {datagrams}"
    );
    for (tile, (&then, &stopped)) in at_stop.iter().zip(&idle).enumerate() {
        assert!(
            stopped - then <= packets_a_frame * 2,
            "tile {tile} took {} packets after it was told to stop",
            stopped - then
        );
    }
    assert_eq!(idle, after, "a tile went on receiving after stop_receiving");
    assert!(
        stopping < Duration::from_millis(DESTROY_MS),
        "stop_receiving took {stopping:?}: it destroyed a decoder, whose teardown it exists to \
         put off"
    );
    assert!(
        shutting >= Duration::from_millis(2 * DESTROY_MS),
        "the shutdown took {shutting:?}: the decoders kept by stop_receiving were not destroyed \
         there"
    );
}

/// **A session that ends on its own lets its consumer know at once**
/// (MV-26's review). Keeping the decoder for its engine to destroy kept
/// the frame senders with it, so every ended session's queue stayed
/// connected until the engine shut down: a consumer waiting for the end
/// waited out its own timeout (20 s a session in `coded_lifecycle`). The
/// decoder alone is kept; the queue disconnects as the session ends, and
/// the shutdown that destroys the decoder afterwards is prompt too.
#[test]
fn a_tile_whose_stream_ends_disconnects_at_once_and_shuts_down_promptly() {
    const SHORT: u64 = 10;
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    std::env::set_var(
        lunalux_codec_null::DESTROY_DELAY_ENV,
        DESTROY_MS.to_string(),
    );
    let (sdp, mut datagrams) = capture(&plugin);
    datagrams.retain(|(frame, _)| *frame < SHORT);

    let parsed = lunalux_sdp::parse(&sdp).expect("the sender's SDP parses");
    let config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let opened = Arc::new(Mutex::new(None));
    let (source, taken) = paced(&datagrams, &opened);
    let queue = engine
        .add_coded_receiver_with_source(config, source, FlowId(0), &plugin)
        .expect("a compressed session starts")
        .into_frames();

    // The stream lasts SHORT × FRAME_GAP (100 ms); a second is generous.
    *opened.lock().unwrap() = Some(Instant::now());
    let deadline = Instant::now() + Duration::from_secs(1);
    while queue.is_connected() && Instant::now() < deadline {
        while queue.try_recv().is_some() {}
        thread::sleep(Duration::from_millis(2));
    }
    let disconnected = !queue.is_connected();
    let began = Instant::now();
    engine.shutdown();
    let shutting = began.elapsed();
    drop(engine);
    drop(dir);

    assert_eq!(
        taken.load(Ordering::Relaxed),
        datagrams.len() as u64,
        "the session did not take the whole stream"
    );
    assert!(
        disconnected,
        "the stream ended but the frame queue was still connected a second after it opened: \
         the ended session held its senders until the engine shut down"
    );
    assert!(
        shutting < Duration::from_secs(1),
        "shutting down one ended compressed session took {shutting:?}"
    );
}
