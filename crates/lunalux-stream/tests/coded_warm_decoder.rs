//! **LX-15's claim: a decoder is warm before its first frame.**
//!
//! ```text
//!   CodedSender ──▶ lo0 ──▶ captured datagrams ──▶ replayed a frame every 10 ms
//!                                                      │
//!                           session thread ◀───────────┘
//!                                 │
//!                           hand-off (2 frames) ──▶ decode thread
//!                                                   (first finish: 150 ms)
//! ```
//!
//! LX-10 measured every Vulkan decoder's first frame at 110–200 ms, and
//! 2–9 frames per tile dropped behind it at start-up. Here the null codec
//! is made to take 150 ms over its first `finish` only
//! (`FIRST_DECODE_DELAY_ENV`) and the stream arrives a frame every 10 ms,
//! so a decoder that met its first real frame cold would let ~15 frames
//! into a two-frame hand-off and drop most of them. Warmed while the
//! receiver is prepared, before its source opens, it drops none.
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

use lunalux_codec_host::{CodecFrameMut, CodecPlugin, CodecRegistry, FrameStorageMut, PlaneMut};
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
const FIRST_DECODE_MS: u64 = 150;
const FRAME_GAP: Duration = Duration::from_millis(10);
const HANDOFF_FRAMES: usize = 2;

/// Run a real compressed sender at a socket and keep every datagram of its
/// first `FRAMES` frames with the frame each belongs to, plus its SDP —
/// `coded_decode_thread`'s capture.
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
    config.name = "coded warm decoder".to_string();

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

/// Hands frame `k`'s packets over `k × FRAME_GAP` after it is opened — a
/// stream arriving at 100 frames a second.
struct Paced {
    packets: VecDeque<(u64, RxPacket)>,
    opened: Arc<Mutex<Option<Instant>>>,
}

impl PacketSource for Paced {
    fn try_recv(&mut self) -> Option<RxPacket> {
        let opened = (*self.opened.lock().unwrap())?;
        let (frame, _) = self.packets.front()?;
        if opened.elapsed() < FRAME_GAP * *frame as u32 {
            return None;
        }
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

#[test]
fn a_decoder_slow_on_its_first_frame_drops_nothing_at_start_up() {
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    let (sdp, datagrams) = capture(&plugin);

    std::env::set_var(
        lunalux_codec_null::FIRST_DECODE_DELAY_ENV,
        FIRST_DECODE_MS.to_string(),
    );

    let parsed = lunalux_sdp::parse(&sdp).expect("the sender's SDP parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    config.frame_queue_capacity = HANDOFF_FRAMES;
    config.frame_pool_frames = 8;

    // The seam is real: a fresh decoder's first finish takes the delay, and
    // its second does not. Without this a zero below could mean the seam
    // never fired.
    {
        let mut decoder = plugin
            .decoder(config.codec_config())
            .expect("a null decoder");
        let mut planes = vec![0u8; WIDTH as usize * HEIGHT as usize * 4];
        let mut time_finish = || {
            let began = Instant::now();
            let (y, rest) = planes.split_at_mut(WIDTH as usize * HEIGHT as usize * 2);
            let (cb, cr) = rest.split_at_mut(WIDTH as usize * HEIGHT as usize);
            // 4:2:2 at 10 bits: two bytes a sample, half-width chroma.
            let mut out = [
                PlaneMut {
                    data: y,
                    stride: WIDTH as usize * 2,
                },
                PlaneMut {
                    data: cb,
                    stride: WIDTH as usize,
                },
                PlaneMut {
                    data: cr,
                    stride: WIDTH as usize,
                },
            ];
            decoder
                .finish(&mut CodecFrameMut {
                    width: WIDTH,
                    height: HEIGHT,
                    chroma: config.frame_chroma(),
                    depth: config.frame_depth(),
                    storage: FrameStorageMut::HostPlanes(&mut out),
                })
                .expect("an empty finish is legal");
            began.elapsed()
        };
        assert!(time_finish() >= Duration::from_millis(FIRST_DECODE_MS));
        assert!(time_finish() < Duration::from_millis(FIRST_DECODE_MS));
    }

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
    let opened = Arc::new(Mutex::new(None));
    let source = Paced {
        packets,
        opened: Arc::clone(&opened),
    };

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let prepared_from = Instant::now();
    let receiver = engine
        .add_coded_receiver_with_source(config, source, FlowId(0), &plugin)
        .expect("a compressed session starts");
    // The first finish was paid here, before a packet could arrive.
    let preparing = prepared_from.elapsed();
    let stats = receiver.stats_handle();
    let queue = receiver.into_frames();

    *opened.lock().unwrap() = Some(Instant::now());
    let mut delivered = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    while queue.is_connected() && Instant::now() < deadline {
        while queue.try_recv().is_some() {
            delivered += 1;
        }
        thread::sleep(Duration::from_millis(2));
    }
    while queue.try_recv().is_some() {
        delivered += 1;
    }
    engine.shutdown();
    std::env::remove_var(lunalux_codec_null::FIRST_DECODE_DELAY_ENV);
    let s = stats.snapshot();

    assert!(
        preparing >= Duration::from_millis(FIRST_DECODE_MS),
        "the receiver was ready in {preparing:?}: its decoder was not warmed before its \
         source opened"
    );
    assert_eq!(
        s.frames_dropped_decoder_behind, 0,
        "frames dropped behind a cold decoder at start-up: {s:?}"
    );
    assert_eq!(s.packets_lost, 0, "{s:?}");
    assert_eq!(s.frames_dropped_decode, 0, "{s:?}");
    assert_eq!(
        s.frames_delivered + s.frames_dropped_partial_start,
        FRAMES,
        "every frame is delivered: {s:?}"
    );
    assert_eq!(delivered, s.frames_delivered, "{s:?}");
    // The warm-up's own finish is not a frame anybody received.
    assert!(
        s.decode.worst_ns < Duration::from_millis(FIRST_DECODE_MS).as_nanos() as u64,
        "a real frame paid the first decode: {s:?}"
    );
}
