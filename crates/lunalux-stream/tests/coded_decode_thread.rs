//! **LX-10's claim: a decoder that falls behind costs whole frames,
//! counted, and never a packet.**
//!
//! ```text
//!   CodedSender ──▶ lo0 ──▶ captured datagrams ──▶ replayed all at once
//!                                                      │
//!                           session thread ◀───────────┘  drains them in milliseconds
//!                                 │
//!                           hand-off (2 frames) ──▶ decode thread, 40 ms a frame
//! ```
//!
//! Before LX-10 the session thread ran the decoder, so a decoder slower
//! than the stream held up the thread draining the packet queue — on a
//! real receiver, that is the queue overflowing and packets lost. Here the
//! null codec is made to take 40 ms a frame (`DECODE_DELAY_ENV`) and the
//! whole capture is handed over at once, so a session thread that still
//! waited on its decoder would take the better part of a second to drain
//! it. It must drain it at once, lose nothing, and account for every
//! frame as either delivered or dropped because the decoder was behind —
//! the newest ones delivered.
//!
//! A test binary of its own because the delay is an environment variable
//! the whole process reads.

mod support;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedReceiverConfig, CodedSenderConfig, Delivery, Engine, PacketSource};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 30;
const FRAMES: u64 = 20;
const DECODE_MS: u64 = 40;
const HANDOFF_FRAMES: usize = 2;

/// Run a real compressed sender at a socket and keep every datagram of its
/// first `FRAMES` frames, plus its SDP — `coded_lifecycle`'s capture.
fn capture(plugin: &CodecPlugin) -> (String, Vec<Vec<u8>>) {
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
    config.name = "coded decode thread".to_string();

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
        if st2110_core::rtp::parse(&buf[..len]).is_ok_and(|p| p.header.marker) {
            frames_seen += 1;
        }
        datagrams.push(buf[..len].to_vec());
    }
    stop.store(true, Ordering::Release);
    let _ = producer.join();
    engine.shutdown();
    assert_eq!(frames_seen, FRAMES, "the sender did not keep up");
    (sdp, datagrams)
}

/// Hands everything over the moment it is opened, and remembers when the
/// session took the last packet.
struct AllAtOnce {
    packets: VecDeque<RxPacket>,
    open: Arc<AtomicBool>,
    drained_at: Arc<Mutex<Option<Instant>>>,
}

impl PacketSource for AllAtOnce {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if !self.open.load(Ordering::Acquire) {
            return None;
        }
        let packet = self.packets.pop_front();
        if packet.is_some() && self.packets.is_empty() {
            *self.drained_at.lock().unwrap() = Some(Instant::now());
        }
        packet
    }
    fn is_running(&self) -> bool {
        !self.open.load(Ordering::Acquire) || !self.packets.is_empty()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot::default()
    }
    fn queued(&self) -> usize {
        self.packets.len()
    }
}

#[test]
fn a_slow_decoder_costs_whole_frames_and_never_holds_up_the_packets() {
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    let (sdp, datagrams) = capture(&plugin);

    std::env::set_var(lunalux_codec_null::DECODE_DELAY_ENV, DECODE_MS.to_string());

    let parsed = lunalux_sdp::parse(&sdp).expect("the sender's SDP parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    config.frame_queue_capacity = HANDOFF_FRAMES;
    config.frame_pool_frames = 8;

    // TOOL-08: the packets are stamped on the engine's own clock, as a
    // real packet source stamps them, so each frame's `receive` — first
    // packet to hand-over — is a real figure on that clock.
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let stamped = timebase.now().0;
    let pool = BufferPool::new(datagrams.len(), 2048).expect("one buffer per datagram");
    let packets = datagrams
        .iter()
        .enumerate()
        .map(|(index, datagram)| {
            let mut data = pool.acquire().expect("one buffer per datagram");
            data.fill_mut()[..datagram.len()].copy_from_slice(datagram);
            data.set_len(datagram.len());
            RxPacket {
                data,
                rx_time: MediaTime(stamped + index as i64 * 1_000),
                flow: FlowId(0),
            }
        })
        .collect();
    let open = Arc::new(AtomicBool::new(false));
    let drained_at = Arc::new(Mutex::new(None));
    let source = AllAtOnce {
        packets,
        open: Arc::clone(&open),
        drained_at: Arc::clone(&drained_at),
    };

    let mut engine = Engine::new(timebase);
    let receiver = engine
        .add_coded_receiver_with_source(config, source, FlowId(0), &plugin)
        .expect("a compressed session starts");
    let stats = receiver.stats_handle();
    let queue = receiver.into_frames();

    let opened = Instant::now();
    open.store(true, Ordering::Release);
    let mut indices = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while queue.is_connected() && Instant::now() < deadline {
        while let Some(frame) = queue.try_recv() {
            indices.push(frame.index);
        }
        thread::sleep(Duration::from_millis(2));
    }
    while let Some(frame) = queue.try_recv() {
        indices.push(frame.index);
    }
    let finished = opened.elapsed();
    engine.shutdown();
    std::env::remove_var(lunalux_codec_null::DECODE_DELAY_ENV);
    let s = stats.snapshot();

    // The session thread drained the whole capture without waiting on one
    // decode. Waiting on each would have taken FRAMES x 40 ms = 800 ms.
    let drained = drained_at
        .lock()
        .unwrap()
        .expect("every packet was taken")
        .duration_since(opened);
    assert!(
        drained < Duration::from_millis(DECODE_MS * 5),
        "the session thread took {drained:?} to drain what arrived at once — it waited on \
         its decoder; {s:?}"
    );

    // Nothing lost below the frame: every packet and every unit arrived.
    assert_eq!(s.packets_lost, 0, "{s:?}");
    assert_eq!(s.units_lost, 0, "{s:?}");
    assert_eq!(s.frames_dropped_no_buffer, 0, "{s:?}");
    assert_eq!(s.frames_dropped_decode, 0, "{s:?}");

    // The decoder fell behind, and that is counted by name and in frames.
    assert!(s.frames_dropped_decoder_behind > 0, "{s:?}");
    assert!(
        s.has_unexplained_drops(),
        "a frame the machine could not decode is not clean"
    );
    assert_eq!(
        s.frames_delivered + s.frames_dropped_decoder_behind + s.frames_dropped_partial_start,
        FRAMES,
        "every frame is delivered or counted: {s:?}"
    );
    assert_eq!(indices.len() as u64, s.frames_delivered, "{s:?}");
    // Newest wins: the last frame of the stream is among those decoded,
    // and what was delivered is in order.
    assert!(indices.windows(2).all(|w| w[0] < w[1]), "{indices:?}");
    assert_eq!(
        indices.last().copied(),
        Some(FRAMES - 1 - s.frames_dropped_partial_start)
    );
    // What a frame waited in the hand-off is measured: at least one frame
    // waited behind a whole decode.
    assert!(
        s.decode_wait.worst_ns >= Duration::from_millis(DECODE_MS / 2).as_nanos() as u64,
        "{s:?}"
    );
    assert!(finished >= Duration::from_millis(DECODE_MS), "{finished:?}");

    // TOOL-08: every frame handed over is timed from its first packet, and
    // that time holds the wait for the decoder and the decode inside it.
    assert_eq!(s.receive.count, s.frames_delivered, "{s:?}");
    assert!(
        s.receive.mean_ns >= Duration::from_millis(DECODE_MS).as_nanos() as u64,
        "a frame decoded for {DECODE_MS} ms after its packets arrived: {s:?}"
    );
    assert!(
        s.receive.mean_ns >= s.decode.mean_ns + s.decode_wait.mean_ns,
        "receive holds decode_wait and decode: {s:?}"
    );
}
