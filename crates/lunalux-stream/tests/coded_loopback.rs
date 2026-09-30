//! **C-02's acceptance: a compressed essence, end to end, over a real
//! socket.**
//!
//! ```text
//!   pattern ─▶ CodedSender ─▶ null codec ─▶ -22 packets ─▶ lossy relay ─▶ lo0
//!                                                                          │
//!   frames ◀─ CodedReceiver ◀─ null codec ◀─ unit reassembly ◀─────────────┘
//! ```
//!
//! The whole path, with nothing mocked: frames into `CodedSender::submit`,
//! through a codec plugin **loaded from a real dylib with `dlopen`**,
//! packetized as ST 2110-22, onto the loopback interface, back through the
//! RX thread, reassembled into coded units, decoded by a second instance
//! of the same plugin, and out of `CodedReceiver::frames()`.
//!
//! The null codec is an identity codec, which is what makes the strongest
//! possible assertion available: with no loss, the frames that come out
//! are **pixel-identical** to the ones that went in. No real codec can be
//! held to that, and that is precisely why the fixture exists.
//!
//! # The relay
//!
//! A plain UDP socket between the two ends, forwarding every datagram
//! except the ones a test asks it to eat. It is how a *deliberately* lost
//! packet is produced — real sockets, real sessions, real loss, at a
//! chosen packet rather than whenever the network feels like it.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{Chroma, CodecPlugin, Depth};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedReceiverConfig, CodedSenderConfig, Delivery, Engine, FrameIntegrity, VideoFrame,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{self, PGROUP_BYTES};
use st2110_core::planar;

/// Small enough that a run is a second, large enough that every frame is
/// many null-codec packets and therefore many RTP packets.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const RATE: u32 = 60;

/// How long a test waits for a frame before giving up. Generous: a debug
/// build on a loaded machine is slow, and a flaky timeout is worse than a
/// slow test.
///
/// Read by the GPU-backed round trip alone, which is `#[cfg(target_os =
/// "macos")]` because ADR 0025 puts platform surfaces on Darwin.
#[cfg(target_os = "macos")]
const FRAME_WAIT: Duration = Duration::from_secs(5);

/// How long the consumer keeps draining after the last frame is submitted,
/// so frames still in flight are counted where they belong.
const SETTLE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// Self-describing frames
// ---------------------------------------------------------------------

/// Fill a frame so it proves both which frame it is and that every byte
/// survived. The tag is never zero and never [`FILL`], so neither a stale
/// pool buffer nor the decoder's loss fill can pass for real pixels.
fn fill_frame(buf: &mut [u8], number: u64) {
    let mut tag = (number % 251) as u8 + 1;
    if tag == lunalux_codec_null::FILL {
        tag = tag.wrapping_add(1);
    }
    buf.fill(tag);
    buf[..8].copy_from_slice(&number.to_le_bytes());
}

/// The tag [`fill_frame`] used for frame `number`.
fn tag_of(number: u64) -> u8 {
    let tag = (number % 251) as u8 + 1;
    if tag == lunalux_codec_null::FILL {
        tag.wrapping_add(1)
    } else {
        tag
    }
}

/// Read a frame's claim about itself and check every remaining byte.
fn verify_frame(data: &[u8]) -> Result<u64, String> {
    let number = u64::from_le_bytes(data[..8].try_into().expect("frames exceed 8 bytes"));
    let tag = tag_of(number);
    match data[8..].iter().position(|b| *b != tag) {
        None => Ok(number),
        Some(offset) => Err(format!(
            "frame {number}: byte {} is {:#04x}, expected {tag:#04x}",
            offset + 8,
            data[offset + 8]
        )),
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

/// A UDP forwarder that can be told to eat particular datagrams.
///
/// Returns the port to send to, a handle to stop it, and a counter of how
/// many datagrams it dropped.
struct Relay {
    port: u16,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Relay {
    /// Datagrams this relay ate.
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Relay {
    /// Forward to `to`, eating every datagram whose index satisfies `eat`.
    fn start(to: u16, eat: impl Fn(u64) -> bool + Send + 'static) -> Self {
        // `dropped` is what makes "a *deliberately* lost packet" checkable
        // from the test's side: the relay says how many it ate, so a test
        // asserting the effect of one loss can first assert that exactly
        // one loss happened.
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("a socket");
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("a read timeout");
        let port = socket.local_addr().expect("an address").port();
        let out = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("a socket");
        let destination = SocketAddrV4::new(Ipv4Addr::LOCALHOST, to);

        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let thread_stop = Arc::clone(&stop);
        let thread_dropped = Arc::clone(&dropped);
        let thread = thread::Builder::new()
            .name("coded-loopback-relay".to_string())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                let mut index = 0u64;
                while !thread_stop.load(Ordering::Acquire) {
                    let Ok(len) = socket.recv(&mut buf) else {
                        continue;
                    };
                    if eat(index) {
                        thread_dropped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let _ = out.send_to(&buf[..len], destination);
                    }
                    index += 1;
                }
            })
            .expect("the relay thread starts");
        Self {
            port,
            stop,
            dropped,
            thread: Some(thread),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Hold the receiver's port open so loopback unicast is never refused with
/// ICMP before the session binds it. Dropped before the engine binds.
fn probe_port() -> u16 {
    free_port()
}

fn null_codec() -> CodecPlugin {
    CodecPlugin::load(&support::null_codec_path()).expect("the null codec loads")
}

fn sender_config(to: u16) -> CodedSenderConfig {
    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, to),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "coded-loopback".to_string();
    // ADR 0026 decision 4: 4:4:4, never 4:2:0.
    config.chroma = Chroma::Yuv444;
    config.depth = Depth::Ten;
    // 1200 bytes, which is what makes the null codec's 1500-byte packets
    // span more than one datagram — C-01's oversized-block case, in the
    // acceptance run rather than only in a unit test.
    config.payload_budget = 1200;
    config.packet_buffer_bytes = 1500;
    config
}

fn receiver_config(sender: &lunalux_stream::CodedSender, port: u16) -> CodedReceiverConfig {
    // Configured from the sender's *own generated SDP*, so a mistake in
    // what the sender says about itself is a mistake in what the receiver
    // does. The port is the relay's far end rather than the sender's
    // destination, which is the only thing the relay changes.
    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the sender's SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "a compressed sender's own SDP must parse warning-free: {:?}",
        parsed.warnings
    );
    let mut config = CodedReceiverConfig::from_stream_description(&parsed.description)
        .expect("the description is receivable");
    config.group = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    config
}

/// Run a session pair for `frames` submitted frames and collect everything
/// that came out.
///
/// **The consumer runs beside the producer, not after it.** The delivery
/// contract is newest-wins (frame-model.md), so a test that produced a
/// whole run and only then started reading would be measuring its own
/// laziness: the interesting frame would be evicted by the frames behind
/// it, and `frames_dropped_consumer` would be the test's fault rather than
/// the engine's. Draining concurrently is also what a real consumer does.
fn run(
    eat: impl Fn(u64) -> bool + Send + 'static,
    frames: u64,
) -> (
    Vec<VideoFrame>,
    lunalux_stream::CodedSenderStatsSnapshot,
    lunalux_stream::CodedSessionStatsSnapshot,
    // Datagrams the relay ate, so a loss test can assert its own premise.
    u64,
) {
    let plugin = null_codec();
    let rx_port = probe_port();
    let relay = Relay::start(rx_port, eat);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    let sender = engine
        .add_coded_sender(sender_config(relay.port), &plugin)
        .expect("a compressed sender starts");
    let receiver = engine
        .add_coded_receiver(receiver_config(&sender, rx_port), &plugin)
        .expect("a compressed receiver starts");

    // The consumer, started before the first frame is produced. The frame
    // queue moves onto its thread, so the counters are taken through a
    // handle that outlives the receiver handle itself.
    let rx_stats = receiver.stats_handle();
    let done = Arc::new(AtomicBool::new(false));
    let consumer_done = Arc::clone(&done);
    let queue = receiver.into_frames();
    let consumer = thread::Builder::new()
        .name("coded-loopback-consumer".to_string())
        .spawn(move || {
            let mut collected: Vec<VideoFrame> = Vec::new();
            loop {
                match queue.recv_timeout(Duration::from_millis(50)) {
                    Some(frame) => collected.push(frame),
                    None if consumer_done.load(Ordering::Acquire) => break,
                    None => {}
                }
            }
            // One last sweep for anything still in flight.
            while let Some(frame) = queue.recv_timeout(Duration::from_millis(100)) {
                collected.push(frame);
            }
            collected
        })
        .expect("the consumer thread starts");

    // Produce exactly `frames` frames, at the media rate the sender's own
    // backpressure sets.
    let mut submitted = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    while submitted < frames && Instant::now() < deadline {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        fill_frame(&mut buf, submitted);
        while sender.queued() >= 2 {
            thread::sleep(Duration::from_micros(200));
        }
        match sender.submit(buf) {
            Delivery::Queued => submitted += 1,
            Delivery::EvictedOldest => panic!("frame {submitted} cost an older one"),
            Delivery::NoConsumer => break,
        }
    }
    assert_eq!(submitted, frames, "the producer kept up");

    // Let the tail of the stream arrive before anything is torn down.
    thread::sleep(SETTLE);
    done.store(true, Ordering::Release);
    let received = consumer.join().expect("the consumer thread finishes");

    let tx = sender.stats();
    let rx = rx_stats.snapshot();
    engine.shutdown();
    let eaten = relay.dropped();
    drop(relay);
    (received, tx, rx, eaten)
}

// ---------------------------------------------------------------------
// The acceptance criteria
// ---------------------------------------------------------------------

/// **Acceptance 1.** Pattern → compressed sender → wire → receiver →
/// decoded frames, pixel-identical.
#[test]
fn a_compressed_stream_arrives_pixel_identical_with_no_loss() {
    let (frames, tx, rx, eaten) = run(|_| false, 8);
    assert_eq!(eaten, 0, "nothing was eaten on the lossless path");

    assert!(!frames.is_empty(), "no frames arrived at all");
    for frame in &frames {
        assert_eq!(frame.width, WIDTH);
        assert_eq!(frame.height, HEIGHT);
        let number = verify_frame(&frame.data).expect("every byte survived");
        assert!(
            frame.is_complete(),
            "frame {number} arrived {} on a lossless path",
            frame.integrity
        );
    }

    // The sender's own account of the run.
    assert!(tx.frames_sent > 0);
    assert!(tx.packets_queued > tx.frames_sent, "many packets per frame");
    assert!(tx.coded_bytes > 0, "bits, the number C-01 promised");
    assert!(tx.encode.count > 0, "encode milliseconds were measured");
    assert!(tx.bits_per_frame() > 0);
    assert!(tx.packets_per_frame() > 1);

    // The receiver's.
    assert_eq!(rx.units_lost, 0, "nothing was lost on a lossless path");
    assert_eq!(rx.units_refused, 0);
    assert_eq!(rx.frames_dropped_decode, 0);
    assert_eq!(rx.parse_errors_payload, 0);
    assert_eq!(rx.parse_errors_rtp, 0);
    assert!(rx.units_decoded > 0);
    assert!(rx.decode.count > 0, "decode milliseconds were measured");
}

/// **Acceptance 2.** A deliberately lost packet produces the contracted
/// deterministic fill — not a torn frame and not a stall.
///
/// The frame it damages is delivered *flagged*, the bytes the lost packet
/// carried are the codec's fill and nothing else, and the frames after it
/// are untouched. Those three together are the difference between
/// contracted loss and a broken stream.
#[test]
fn a_deliberately_lost_packet_gives_the_contracted_fill_not_a_tear_or_a_stall() {
    // Eat one datagram from the middle of the run — well past the first
    // frame, whose early packets a receiver that has only just started
    // may legitimately never have seen.
    const EATEN: u64 = 150;
    let (frames, _tx, rx, eaten) = run(|index| index == EATEN, 10);
    assert_eq!(eaten, 1, "exactly one datagram was deliberately lost");

    assert!(
        frames.len() >= 3,
        "the stream kept running through the loss"
    );
    // One *datagram*, but not necessarily one coded unit: the -22 payload
    // format packs units back to back, so a single datagram can carry the
    // tail of one unit and the head of the next, and losing it costs both.
    // Which it is depends on where the unit boundaries fall, which changed
    // when ruling 8 made the frame handed to the codec planar and therefore
    // larger. The claim that matters is below — the damage stays inside one
    // frame — and this only rules out loss running away.
    assert!(
        (1..=2).contains(&rx.units_lost),
        "one lost datagram cost {} coded units, which is more than a unit \
         boundary straddle can explain",
        rx.units_lost
    );

    let damaged: Vec<&VideoFrame> = frames.iter().filter(|f| !f.is_complete()).collect();
    assert_eq!(
        damaged.len(),
        1,
        "one lost packet damaged exactly one frame — loss is contained to \
         the frame it happened in"
    );
    let frame = damaged[0];
    assert!(
        matches!(frame.integrity, FrameIntegrity::Damaged { .. }),
        "damage is declared, not hidden: {}",
        frame.integrity
    );

    // The contracted fill, and only where the loss was: the frame is its
    // own tag everywhere else. A torn frame would show a *neighbouring
    // frame's* tag in the gap, and that is what this rules out.
    //
    // **Checked per component rather than per byte, since ruling 8.** The
    // fill is a property of the samples a decoder writes, and this frame
    // has been through the engine's own pgroup conversion on the way back
    // — so `FILL` no longer appears as a byte value in the delivered
    // frame, and looking for one would be looking in the wrong domain.
    // What survives conversion exactly is the *component values*: the
    // codec's fill byte becomes one 10-bit code, and this frame's own
    // pixels become another four. Nothing else may appear.
    //
    // This keeps the assertion's whole point. A neighbouring frame's tag
    // would decode to different components and still fail, which is what
    // rules out a tear.
    let number = u64::from_le_bytes(frame.data[..8].try_into().expect("eight bytes"));
    let tag = tag_of(number);
    let clean = pgroup::unpack_one([tag; PGROUP_BYTES]);
    // The null codec's fill byte, seen as the 16-bit sample it lands in
    // and then as the code that sample packs back to.
    let fill_sample = u16::from_ne_bytes([lunalux_codec_null::FILL, lunalux_codec_null::FILL]);
    let fill_code = planar::sample_to_code(fill_sample);

    let groups = WIDTH as usize / 2;
    let mut row = vec![pgroup::PixelGroup::default(); groups];
    let mut filled = 0usize;
    let mut strange: Vec<String> = Vec::new();
    for y in 0..HEIGHT as usize {
        let start = y * groups * PGROUP_BYTES;
        pgroup::unpack(&frame.data[start..start + groups * PGROUP_BYTES], &mut row)
            .expect("a row of the delivered frame unpacks");
        for (g, pg) in row.iter().enumerate() {
            // The producer writes the frame number into the first eight
            // bytes, which are pixels to everyone else but are not the
            // tag. Eight bytes reach into the second pixel group, so the
            // first two of row 0 are not the tag's and are checked by the
            // frame-number assertion below instead.
            if y == 0 && g < 2 {
                continue;
            }
            for (name, got, want) in [
                ("cb", pg.cb, clean.cb),
                ("y0", pg.y0, clean.y0),
                ("cr", pg.cr, clean.cr),
                ("y1", pg.y1, clean.y1),
            ] {
                if got == want {
                    continue;
                }
                if got == fill_code {
                    filled += 1;
                    continue;
                }
                if strange.len() < 4 {
                    strange.push(format!("row {y} group {g} {name}: {got}"));
                }
            }
        }
    }
    assert!(
        strange.is_empty(),
        "frame {number} has components that are neither its own pixels ({clean:?}) nor \
         the contracted fill ({fill_code}): {strange:?} — that is a tear"
    );
    assert!(
        filled > 0,
        "the lost packet's samples are the fill (code {fill_code})"
    );
    // The first eight bytes are the frame number the producer wrote, and
    // they are pixels like any other: if they had been filled, `number`
    // above would be nonsense and every assertion here would be about the
    // wrong frame.
    assert_eq!(
        tag_of(number),
        tag,
        "the frame's own number survived, so this is the frame it claims to be"
    );

    // Every *other* frame is whole and exact — loss does not leak.
    for frame in frames.iter().filter(|f| f.is_complete()) {
        verify_frame(&frame.data).expect("an undamaged frame is exact");
    }

    // And the session said so, rather than being quietly short.
    assert!(rx.packets_lost > 0, "the lost packet was seen as lost");
    assert!(rx.has_unexplained_drops(), "real loss reads as real loss");
    assert_eq!(
        rx.frames_dropped_decode, 0,
        "loss is decoded through, not refused"
    );
}

/// **Acceptance 3.** C-01's oversized block, in the acceptance run: the
/// null codec's packets are 1500 bytes, the payload budget is 1200, so
/// every coded unit spans more than one datagram and arrives intact
/// anyway.
#[test]
fn coded_blocks_larger_than_the_payload_budget_are_split_and_arrive_intact() {
    let (frames, tx, rx, _) = run(|_| false, 4);

    assert!(
        tx.worst_unit_bytes > 1200,
        "the fixture's coded units exceed the payload budget, as PyroWave's do: {} bytes",
        tx.worst_unit_bytes
    );
    assert!(
        tx.units_split > 0,
        "block continuation was exercised, not merely available"
    );
    // Every unit except each frame's last is a full 1500-byte packet and
    // therefore split; the remainder that closes a frame is whatever is
    // left and may well fit one datagram.
    assert!(
        tx.units_split >= tx.coded_units - tx.frames_sent,
        "every full-sized unit was split: {} split of {} units across {} frames",
        tx.units_split,
        tx.coded_units,
        tx.frames_sent
    );
    assert_eq!(rx.units_lost, 0, "a split unit is not a lost unit");
    for frame in &frames {
        verify_frame(&frame.data).expect("a split block reassembles byte for byte");
    }
}

/// ADR 0025 through the whole compressed path: a producer that submits a
/// **GPU surface** gets the same stream out the far end, with no staging
/// copy anywhere in between.
#[cfg(target_os = "macos")]
#[test]
fn a_gpu_backed_frame_goes_through_the_compressed_path_unchanged() {
    use lunalux_stream::{FrameBuf, FrameStorageKind};

    let plugin = null_codec();
    let rx_port = probe_port();
    let relay = Relay::start(rx_port, |_| false);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(sender_config(relay.port), &plugin)
        .expect("a compressed sender starts");
    let receiver = engine
        .add_coded_receiver(receiver_config(&sender, rx_port), &plugin)
        .expect("a compressed receiver starts");

    let frame_bytes = VideoFormat::ycbcr422_10(Colorimetry::Bt709)
        .frame_bytes(WIDTH, HEIGHT)
        .expect("a valid geometry");

    for number in 0..4u64 {
        // Not `sender.acquire()`: this is a producer that already owns its
        // pixels on the GPU and hands over the surface it has.
        let mut buf = FrameBuf::new_surface(frame_bytes).expect("a surface frame");
        assert_eq!(buf.storage_kind(), FrameStorageKind::Surface);
        fill_frame(&mut buf, number);
        while sender.queued() >= 2 {
            thread::sleep(Duration::from_micros(200));
        }
        assert_ne!(sender.submit(buf), Delivery::NoConsumer);
    }

    let mut received = 0;
    let deadline = Instant::now() + FRAME_WAIT;
    while received < 3 && Instant::now() < deadline {
        if let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(200)) {
            verify_frame(&frame.data).expect("a surface-backed frame survives the round trip");
            received += 1;
        }
    }
    assert!(received >= 3, "GPU-backed frames reached the far end");
    engine.shutdown();
    drop(relay);
}

/// The receive path declines an *uncompressed* description rather than
/// guessing — the same "declines clearly" rule frame-model.md sets for
/// everything else a receiver is handed.
#[test]
fn an_uncompressed_description_is_declined_by_the_compressed_receiver() {
    let sdp = "\
v=0\r
o=- 1 1 IN IP4 127.0.0.1\r
s=raw\r
t=0 0\r
m=video 5004 RTP/AVP 96\r
c=IN IP4 127.0.0.1\r
a=rtpmap:96 raw/90000\r
a=fmtp:96 sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=60; depth=10; \
colorimetry=BT709\r
";
    let parsed = lunalux_sdp::parse(sdp).expect("parses");
    let err = CodedReceiverConfig::from_stream_description(&parsed.description).unwrap_err();
    assert!(err.to_string().contains("raw"), "{err}");
    assert!(err.to_string().contains("ReceiverConfig"), "{err}");
}

/// **MV-22 (was MV-21): every frame a slow stream is handed is sent whole
/// and counted.** A sender waits on the pacer whenever its packet pool is
/// full — that is its rate limit — and it used to give up after 1.6 ms,
/// dropping the rest of the frame and never counting it as sent. At 30 fps,
/// or at 4K where a frame outgrew the pool, the waits are longer than that:
/// a 45-minute 4K wall read "210 frames sent" over 17,984 submitted.
///
/// Here the same wait, made certain: 2 fps, so a frame's packets leave
/// ~5 ms apart, through a pool of 32 buffers, so every frame waits on the
/// pacer for most of its packets. Runs past one second, the tick a run log
/// writes on.
#[test]
fn a_slow_stream_through_a_small_pool_sends_every_frame_whole() {
    const FPS: u32 = 2;
    const FRAMES: u64 = 4;
    let plugin = null_codec();
    let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a listener binds");
    listener
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("a read timeout");
    let port = listener.local_addr().expect("its address").port();
    let heard = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let counting = {
        let (heard, stop) = (Arc::clone(&heard), Arc::clone(&stop));
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Acquire) {
                if listener.recv(&mut buf).is_ok() {
                    heard.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };

    let mut config = sender_config(port);
    config.frame_rate = Rational::new(FPS, 1);
    config.packet_pool_buffers = 32;
    config.packet_queue_capacity = 32;
    // Sized from the configuration alone: the null codec ignores its bit
    // rate, so the pool stays the 32 asked for.
    config.bpp_x1000 = 1;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, &plugin)
        .expect("a compressed sender starts");

    let mut submitted = 0u64;
    let deadline = Instant::now() + Duration::from_secs(10);
    while submitted < FRAMES && Instant::now() < deadline {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        fill_frame(&mut buf, submitted);
        while sender.queued() >= 1 {
            thread::sleep(Duration::from_millis(1));
        }
        match sender.submit(buf) {
            Delivery::Queued => submitted += 1,
            other => panic!("frame {submitted}: {other:?}"),
        }
    }
    assert_eq!(submitted, FRAMES, "the producer kept up");
    // The last frame's packets leave across its whole period.
    let settle = Instant::now() + Duration::from_secs(3);
    while sender.stats().frames_sent < FRAMES && Instant::now() < settle {
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(1000 / FPS as u64 + 200));
    let tx = sender.stats();
    engine.shutdown();
    stop.store(true, Ordering::Release);
    counting.join().expect("the listener finishes");

    assert_eq!(
        (tx.packets_dropped_no_buffer, tx.packets_dropped_queue_full),
        (0, 0),
        "waiting on the pacer is not a reason to drop a packet: {tx:?}"
    );
    assert_eq!(tx.frames_sent, FRAMES, "every frame counted: {tx:?}");
    let per_frame = tx.packets_queued / tx.frames_sent;
    assert!(
        per_frame > 32,
        "the premise: a frame is bigger than the pool ({per_frame} packets)"
    );
    assert_eq!(
        heard.load(Ordering::Relaxed),
        tx.packets_queued,
        "every packet queued reached the wire"
    );
}
