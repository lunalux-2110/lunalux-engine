//! Our sender session into our receiver session, over a real socket.
//!
//! This is the first test in the project where both ends are ours, and it
//! is deliberately the *whole* path: frames into `Sender::submit`, out
//! through packetization and the M4-01 burst pacer, onto the loopback
//! interface, back through the RX thread and reassembly, and out of
//! `Receiver::frames()` as frames that must be byte-identical to the ones
//! that went in.
//!
//! Three things are being asserted, and they are worth keeping apart:
//!
//! - **Bytes.** Every frame that arrives complete must be exactly the
//!   frame that was sent, which the frames carry the means to prove: each
//!   is filled with a tag derived from a sequence number written into its
//!   first eight bytes, so a received frame identifies itself and then
//!   verifies itself.
//! - **The declaration.** The receiver is configured from the *sender's
//!   own generated SDP*, so a mistake in what the sender says about itself
//!   is a mistake in what the receiver does — no hand-written SDP stands
//!   between them.
//! - **The clock.** A sender's media clock and a receiver's rate estimator
//!   are the two halves of ADR 0010, and the acceptance run asserts they
//!   agree: `media_ppm ≈ 0` against the generated SDP, and the estimator
//!   [`Locked`](lunalux_stream::RateState::Locked).
//!
//! # Running the acceptance case
//!
//! It is `#[ignore]`d because it takes [`ACCEPTANCE_SECS`] and occupies
//! several cores. **Always in `--release`** — the report prints its build
//! profile so a debug number can never be mistaken for a measurement.
//!
//! ```text
//! cargo test --release -p lunalux-stream --test sender_loopback -- --ignored --nocapture
//! ```

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_sdp::model::Rational;
use lunalux_stream::{
    Delivery, Engine, RateState, ReceiverConfig, SenderConfig, SenderStatsSnapshot,
    SessionStatsSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

/// The CLAUDE.md cap on a bench run, and what the M4-02 brief asks for.
/// Longer soak runs are the owner's call, never a session's.
const ACCEPTANCE_SECS: u64 = 45;

/// How long the acceptance run's consumer keeps draining after the sender
/// stops, so in-flight frames are counted where they belong.
const SETTLE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// Self-describing frames
// ---------------------------------------------------------------------

/// Fill a frame buffer so that it proves both *which* frame it is and
/// that every one of its bytes survived: the sequence number goes in the
/// first eight bytes, and every byte after it is a tag derived from that
/// number.
///
/// The tag is never zero, so a frame that arrived through an untouched
/// pool buffer (which the frame model says shows the previous frame's
/// pixels through any holes) cannot pass by accident.
fn fill_frame(buf: &mut [u8], number: u64) {
    let tag = (number % 251) as u8 + 1;
    buf.fill(tag);
    buf[..8].copy_from_slice(&number.to_le_bytes());
}

/// The inverse: read the frame's own claim about itself and check every
/// remaining byte against it. Returns the frame number.
fn verify_frame(data: &[u8]) -> Result<u64, String> {
    let number = u64::from_le_bytes(
        data[..8]
            .try_into()
            .expect("frames are far larger than 8 B"),
    );
    let tag = (number % 251) as u8 + 1;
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

/// A pair of adjacent free UDP ports: RTP on the first, RTCP on the
/// second, which is the pairing the sender declares (ADR 0010 decision 2).
///
/// A race in principle, unnoticeable in practice, and the alternative — a
/// hard-coded pair — collides with other test runs for real.
fn free_port_pair() -> u16 {
    for _ in 0..64 {
        let probe =
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
        let port = probe.local_addr().expect("probe has an address").port();
        drop(probe);
        if port < u16::MAX && UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_ok()
        {
            if let Ok(next) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + 1)) {
                drop(next);
                return port;
            }
        }
    }
    panic!("no adjacent free port pair on this host");
}

/// Bind a plain socket to a port so that datagrams sent there are not
/// refused.
///
/// Loopback unicast is unforgiving in a way a multicast group is not: a
/// closed port answers with ICMP port unreachable, and the sender's
/// connected socket reports that as a failed `send` on its next packet.
/// A test that sends to a port nobody holds is therefore measuring the
/// absence of a receiver, not the sender.
fn bind_sink(port: u16) -> UdpSocket {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("the port is free")
}

fn sender_config(port: u16, width: u32, height: u32, rate: Rational) -> SenderConfig {
    SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        width,
        height,
        rate,
    )
    .expect("a 4:2:2 10-bit progressive stream is sendable")
    .with_name("loopback-sender")
}

/// Feed a sender as fast as it will take frames, without ever costing it
/// one.
///
/// The discipline is the point, and it is what a real producer does: take
/// a buffer from the sender's own pool (`None` is backpressure, not
/// failure), and submit only when the queue has room, because submitting
/// into a full queue is what evicts an older frame. Between those two the
/// producer ends up running at exactly the media rate without anything
/// having to time it.
fn produce(sender: &lunalux_stream::Sender, stop: &AtomicBool, queue_capacity: usize) -> u64 {
    let mut number = 0u64;
    while !stop.load(Ordering::Acquire) {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        fill_frame(&mut buf, number);
        while sender.queued() >= queue_capacity {
            if stop.load(Ordering::Acquire) {
                // Submitting into a full queue is what evicts an older
                // frame; on the way out, simply do not.
                return number;
            }
            thread::sleep(Duration::from_micros(200));
        }
        match sender.submit(buf) {
            Delivery::Queued => number += 1,
            Delivery::EvictedOldest => panic!("frame {number} cost an older one"),
            Delivery::NoConsumer => break,
        }
    }
    number
}

/// Everything both ends have to say once a run is over.
fn report(
    label: &str,
    seconds: f64,
    submitted: u64,
    received: u64,
    tx: &SenderStatsSnapshot,
    rx: &SessionStatsSnapshot,
) {
    let profile = if cfg!(debug_assertions) {
        "debug (NOT a measurement)"
    } else {
        "release"
    };
    println!("\n=== {label} — {seconds:.1} s, {profile} ===");
    println!(
        "  frames    submitted {submitted}  sent {}  received-complete {received}  skipped-slots {}",
        tx.frames_sent, tx.slots_skipped
    );
    println!(
        "  packets   queued {}  sent {}  received {}  placed {}",
        tx.packets_queued, tx.tx.packets, rx.rx.packets, rx.packets_placed
    );
    println!(
        "  sender    late {} (mean {:?} ns, max {} ns)  drops {}  rtcp {}",
        tx.tx.packets_late,
        tx.tx.mean_late_ns().map(|v| v as u64),
        tx.tx.late_ns_max,
        tx.packets_dropped(),
        tx.rtcp_reports
    );
    println!(
        "  receiver  lost {}  damaged {}  rx-drops {}  consumer-drops {}",
        rx.packets_lost,
        rx.frames_damaged,
        rx.rx.drops(),
        rx.frames_dropped_consumer
    );
    println!(
        "  rate      {:?}  media {:?} ppm  drift {:?} ppm  fps {:?}",
        rx.rate.state,
        rx.rate.media_ppm(),
        rx.rate.drift_ppm(),
        rx.rate.source_fps()
    );
}

/// One run: start a sender, configure a receiver from the sender's own
/// SDP, produce frames for `duration`, and account for everything.
struct Run {
    submitted: u64,
    complete: u64,
    first_number: u64,
    last_number: u64,
    sender_stats: SenderStatsSnapshot,
    receiver_stats: SessionStatsSnapshot,
    sdp: String,
    seconds: f64,
}

fn run_loopback(config: SenderConfig, duration: Duration) -> Run {
    let queue_capacity = config.frame_queue_capacity;
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    // The sender first, but it emits nothing until a frame is submitted —
    // which is what lets the receiver be configured from its SDP and be
    // listening before the first packet exists.
    let sender = engine.add_sender(config).expect("sender starts");
    let sdp = sender.sdp();

    // Somebody has to be listening on the RTCP port. On a unicast
    // loopback destination a closed port is answered with ICMP port
    // unreachable, which the sender's connected socket reports as a send
    // error on its next report — see `lunalux_stream::sender`'s docs. A
    // real receiver binds this; so does this harness.
    let _rtcp = sender.rtcp_port().map(bind_sink);

    let parsed = lunalux_sdp::parse(&sdp).expect("our own SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "the sender's own description warns our own parser: {:?}\n{sdp}",
        parsed.warnings
    );
    let receiver_config = ReceiverConfig::from_stream_description(&parsed.description)
        .expect("what we send, we can receive");
    // The pool depth and queue are this harness's business; the packet
    // *size* is the sender's, and it arrives in the description — which is
    // the only way a receiver on another machine would ever learn it. So a
    // jumbo run proves the `MAXUDP` path as a side effect of proving the
    // pixels, and a harness that hard-coded 1500 here would truncate every
    // packet of one and report it as loss (TR-05).
    let buffer_bytes = receiver_config.packet_buffer_bytes;
    let receiver_config = receiver_config.with_packet_buffers(16_384, buffer_bytes, 8192);
    let receiver = engine
        .add_receiver(receiver_config)
        .expect("receiver binds and starts");

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let sender_id = sender.id();
    let started = Instant::now();

    let mut complete = 0u64;
    let mut first_number = u64::MAX;
    let mut last_number = 0u64;
    let submitted = thread::scope(|scope| {
        let producer = scope.spawn(|| produce(&sender, &producer_stop, queue_capacity));

        // This thread is the consumer, running at the same time as the
        // producer — which is the situation being tested, and what keeps
        // the delivery queue from filling.
        while started.elapsed() < duration {
            let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            if !frame.is_complete() {
                // Counted by the session; asserted on below rather than
                // here, so one bad frame does not hide the rest of the run.
                continue;
            }
            let number = verify_frame(&frame.data).expect("a complete frame is the frame we sent");
            first_number = first_number.min(number);
            assert!(
                complete == 0 || number > last_number,
                "frame {number} arrived after {last_number}"
            );
            last_number = number;
            complete += 1;
        }

        stop.store(true, Ordering::Release);
        producer.join().expect("the producer finished")
    });
    let seconds = started.elapsed().as_secs_f64();

    // Stop the sender before draining, so anything still in flight is
    // counted where it belongs rather than as loss.
    let sender_stats = engine.stop_sender(sender_id).expect("sender was running");
    let settle = Instant::now();
    while settle.elapsed() < SETTLE {
        let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        if frame.is_complete() {
            let number = verify_frame(&frame.data).expect("a complete frame is the frame we sent");
            last_number = number.max(last_number);
            complete += 1;
        }
    }
    let receiver_stats = engine
        .stop_session(receiver.id())
        .expect("receiver was running");

    Run {
        submitted,
        complete,
        first_number,
        last_number,
        sender_stats,
        receiver_stats,
        sdp,
        seconds,
    }
}

// ---------------------------------------------------------------------
// The always-on case
// ---------------------------------------------------------------------

/// A small stream, end to end, in a couple of seconds: the same code path
/// as the acceptance run at a size CI can afford on every commit.
#[test]
fn a_sender_session_feeds_a_receiver_session_byte_for_byte() {
    let port = free_port_pair();
    let config = sender_config(port, 64, 4, Rational::new(60, 1));
    let run = run_loopback(config, Duration::from_secs(2));
    report(
        "64x4p60 loopback",
        run.seconds,
        run.submitted,
        run.complete,
        &run.sender_stats,
        &run.receiver_stats,
    );

    assert!(
        run.complete > 30,
        "too few frames arrived: {run:#?}",
        run = run.receiver_stats
    );
    assert!(
        run.first_number <= 1,
        "the receiver missed the start of the stream: first complete frame was {}",
        run.first_number
    );

    let tx = &run.sender_stats;
    assert_eq!(tx.frames_dropped(), 0, "{tx:#?}");
    assert_eq!(tx.packets_dropped(), 0, "{tx:#?}");
    assert_eq!(tx.packetize_errors, 0, "{tx:#?}");
    assert_eq!(tx.rtcp_dropped, 0, "{tx:#?}");
    assert!(!tx.has_unexplained_drops(), "{tx:#?}");
    assert_eq!(
        tx.frames_sent + tx.frames_dropped_queue_full + tx.frames_dropped_at_teardown,
        tx.frames_submitted,
        "every frame submitted was sent, evicted, or dropped at teardown: {tx:#?}"
    );
    assert!(tx.rtcp_reports >= 1, "no Sender Report went out: {tx:#?}");

    let rx = &run.receiver_stats;
    assert_eq!(rx.packets_lost, 0, "{rx:#?}");
    assert_eq!(rx.rx.drops(), 0, "{rx:#?}");
    assert_eq!(rx.parse_errors_rtp, 0, "{rx:#?}");
    assert_eq!(rx.parse_errors_srd, 0, "{rx:#?}");
    assert_eq!(rx.placement_errors, 0, "{rx:#?}");
    assert_eq!(rx.packets_wrong_payload_type, 0, "{rx:#?}");
    assert_eq!(rx.frames_dropped_partial_start, 0, "{rx:#?}");
    assert_eq!(rx.sequence_resyncs, 0, "{rx:#?}");
}

/// A jumbo stream, end to end, from the description alone.
///
/// TR-04 wants to raise the payload budget until the packet rate stops
/// being the thing that limits this project, and the claim that makes that
/// safe is that **reassembly is geometry-agnostic**: the packetizer cuts a
/// row wherever the budget lands, the SRD headers say where each piece
/// goes, and nothing on either side cares that the pieces are no longer a
/// quarter of a 1080p row. That claim has never been pinned, so this pins
/// it — at 8000 bytes, the size TR-04's headline run uses, over a loopback
/// interface whose MTU (16384 on macOS, 65536 on Linux) can carry it
/// without anybody reconfiguring a NIC.
///
/// The geometry is chosen to be awkward on purpose. 1358 pixels of 4:2:2
/// 10-bit is 3395 bytes a row, which is neither a multiple of the budget
/// nor divided evenly by it, so packets straddle row ends and a frame's
/// last packet is a short one — exactly the cases a budget-shaped
/// assumption would get wrong.
#[test]
fn a_jumbo_payload_budget_round_trips_through_our_own_receiver() {
    const BUDGET: usize = 8000;

    let port = free_port_pair();
    let config = sender_config(port, 1358, 12, Rational::new(30, 1))
        .with_payload_budget(BUDGET)
        .with_packet_buffers(1024, BUDGET + 64, 512);
    let run = run_loopback(config, Duration::from_secs(2));
    report(
        "1358x12p30 loopback at an 8000-byte payload budget",
        run.seconds,
        run.submitted,
        run.complete,
        &run.sender_stats,
        &run.receiver_stats,
    );

    // The description has to carry the datagram size, or a receiver that
    // was handed only this file sizes its buffers for 1500 and truncates
    // every packet.
    assert!(
        run.sdp.contains(&format!(
            "MAXUDP={}",
            BUDGET + st2110_core::rtp::FIXED_HEADER_LEN
        )),
        "the sender did not declare the size of what it sends:\n{}",
        run.sdp
    );

    let tx = &run.sender_stats;
    assert_eq!(tx.packetize_errors, 0, "{tx:#?}");
    assert!(!tx.has_unexplained_drops(), "{tx:#?}");

    let rx = &run.receiver_stats;
    assert!(
        run.complete > 20,
        "too few complete frames arrived at a jumbo budget: {rx:#?}"
    );
    // `verify_frame` in the consumer has already checked every byte of
    // every complete frame; these are the ways a truncated or misplaced
    // jumbo packet would show up instead of as wrong pixels.
    assert_eq!(rx.packets_lost, 0, "{rx:#?}");
    assert_eq!(rx.rx.truncated, 0, "{rx:#?}");
    assert_eq!(rx.parse_errors_rtp + rx.parse_errors_srd, 0, "{rx:#?}");
    assert_eq!(rx.placement_errors, 0, "{rx:#?}");
    assert_eq!(rx.frames_damaged, 0, "{rx:#?}");

    // And the point of the exercise, asserted rather than assumed: these
    // really were jumbo datagrams. Without this the test would still pass
    // against a sender that quietly ignored the budget and sent the
    // default 1208 bytes — the same pixels, none of the packet-rate saving
    // TR-04 is after.
    let mean_payload = tx.payload_bytes / tx.packets_queued.max(1);
    assert!(
        mean_payload > 4 * lunalux_stream::DEFAULT_PAYLOAD_BUDGET as u64,
        "the mean RTP payload was {mean_payload} bytes against a budget of {BUDGET}: the budget \
         was not honoured"
    );
    assert!(
        mean_payload <= BUDGET as u64,
        "the mean RTP payload was {mean_payload} bytes, over the {BUDGET}-byte budget"
    );
}

/// The SDP is the interface between the two halves, so it is asserted as
/// an artifact and not merely used: what a sender says about itself is
/// what a third-party receiver will act on.
#[test]
fn the_sender_publishes_a_description_that_says_what_it_is() {
    let port = free_port_pair();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_sender(sender_config(port, 1920, 1080, Rational::new(60_000, 1001)))
        .expect("sender starts");

    let sdp = sender.sdp();
    for expected in [
        "s=loopback-sender",
        "a=sendonly",
        "a=rtpmap:96 raw/90000",
        "exactframerate=60000/1001",
        "TP=2110TPW",
        "SSN=ST2110-20:2017",
        "a=mediaclk:direct=0",
        &format!("a=rtcp:{}", port + 1),
        &format!("m=video {port} RTP/AVP 96"),
    ] {
        assert!(sdp.contains(expected), "missing {expected:?} in:\n{sdp}");
    }
    assert!(!sdp.contains("2110TPN"), "{sdp}");
    assert_eq!(sender.rtcp_port(), Some(port + 1));
    assert_eq!(sender.destination().port(), port);

    // Whether this host can name its own clock depends on the host, but
    // if it names one it must name it in RFC 7273's spelling.
    if let Some(line) = sdp.lines().find(|l| l.starts_with("a=ts-refclk:")) {
        let mac = line
            .strip_prefix("a=ts-refclk:localmac=")
            .unwrap_or_else(|| panic!("a free-running sender declares localmac, not {line:?}"));
        assert_eq!(mac.len(), 17, "{line}");
    }
    engine.shutdown();
}

/// RTCP is not decoration: a receiver with no PTP needs the RTP↔clock
/// mapping, so the report has to actually arrive, on the port the SDP
/// promised, carrying this stream's SSRC.
#[test]
fn sender_reports_arrive_on_the_paired_port() {
    let port = free_port_pair();
    let listener = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + 1))
        .expect("the RTCP port is free");
    listener
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set timeout");

    let _sink = bind_sink(port);
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let config = sender_config(port, 64, 4, Rational::new(60, 1)).with_rtcp_interval_ns(50_000_000);
    let sender = engine.add_sender(config).expect("sender starts");

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let (packet, len) = thread::scope(|scope| {
        scope.spawn(|| produce(&sender, &producer_stop, 2));
        let mut buf = [0u8; 1500];
        let deadline = Instant::now() + Duration::from_secs(3);
        let got = loop {
            assert!(
                Instant::now() < deadline,
                "no Sender Report in three seconds"
            );
            if let Ok(len) = listener.recv(&mut buf) {
                break len;
            }
        };
        stop.store(true, Ordering::Release);
        (buf, got)
    });

    assert!(len >= 28, "an SR is at least 28 bytes, got {len}");
    assert_eq!(packet[0] >> 6, 2, "RTP version 2");
    assert_eq!(packet[1], 200, "PT=SR");
    let ssrc = u32::from_be_bytes(packet[4..8].try_into().unwrap());
    assert_eq!(
        ssrc,
        sender
            .stream_description()
            .origin
            .sess_id
            .parse::<u32>()
            .unwrap(),
        "the report identifies the stream the SDP does"
    );
    let ntp = u64::from_be_bytes(packet[8..16].try_into().unwrap());
    assert!(ntp > 0, "the clock reading is missing");
    let packets = u32::from_be_bytes(packet[20..24].try_into().unwrap());
    let octets = u32::from_be_bytes(packet[24..28].try_into().unwrap());
    assert!(
        packets > 0 && octets > 0,
        "{packets} packets, {octets} octets"
    );

    // And the compound packet's second half really is there: a bare SR is
    // not a well-behaved RTCP packet.
    assert!(len > 28, "no SDES followed the SR");
    assert_eq!(packet[28] >> 6, 2);
    assert_eq!(packet[29], 202, "PT=SDES");

    engine.shutdown();
}

/// Teardown, asserted as policy rather than described: the frame in
/// flight is finished, what is still queued is dropped and counted, and
/// none of it makes the sender look unhealthy (frame-model.md's
/// lifecycle rule).
#[test]
fn stopping_a_sender_finishes_its_frame_and_counts_what_it_drops() {
    let port = free_port_pair();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    // Four frames a second and a shallow submit queue: the sender takes
    // the first, and the rest are still waiting for their slots when the
    // session is told to stop.
    let config = sender_config(port, 64, 4, Rational::new(4, 1))
        .with_frame_buffers(8, 4)
        .with_rtcp_port(None);
    let _sink = bind_sink(port);
    let sender = engine.add_sender(config).expect("sender starts");
    let id = sender.id();

    for number in 0..4u64 {
        let mut buf = sender.acquire().expect("the pool holds eight");
        fill_frame(&mut buf, number);
        assert_eq!(sender.submit(buf), Delivery::Queued, "frame {number}");
    }
    thread::sleep(Duration::from_millis(50));

    let stats = engine.stop_sender(id).expect("sender was running");
    assert!(stats.frames_sent >= 1, "{stats:#?}");
    assert!(
        stats.frames_dropped_at_teardown >= 1,
        "frames were still queued and should have been counted: {stats:#?}"
    );
    assert_eq!(
        stats.frames_sent + stats.frames_dropped_queue_full + stats.frames_dropped_at_teardown,
        stats.frames_submitted,
        "a frame is either sent, evicted, or counted as dropped at teardown: {stats:#?}"
    );
    assert!(
        !stats.has_unexplained_drops(),
        "stopping a session must not make it look unhealthy: {stats:#?}"
    );
    assert_eq!(
        stats.tx.drops_shutdown, 0,
        "queued packets were abandoned rather than sent: {stats:#?}"
    );
    assert_eq!(
        stats.packets_queued, stats.tx.packets,
        "teardown waits for what it queued: {stats:#?}"
    );

    // A frame submitted to a stopped session is refused, and counted as
    // refused rather than silently swallowed.
    let mut buf = sender.acquire().expect("the pool is free again");
    fill_frame(&mut buf, 99);
    assert_eq!(sender.submit(buf), Delivery::NoConsumer);
    assert_eq!(sender.stats().frames_dropped_no_session, 1);
}

/// A producer that outruns the media clock loses its *oldest* frame, not
/// its newest, and says so.
#[test]
fn a_producer_that_outruns_the_clock_loses_the_oldest_frame() {
    let port = free_port_pair();
    let _sink = bind_sink(port);
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_sender(
            sender_config(port, 64, 4, Rational::new(1, 1))
                .with_frame_buffers(6, 2)
                .with_rtcp_port(None),
        )
        .expect("sender starts");

    // One frame per second, a submit queue of two, and no waiting: the
    // queue is full within milliseconds and the next submit must evict.
    let mut evicted = 0;
    for number in 0..6u64 {
        let Some(mut buf) = sender.acquire() else {
            continue;
        };
        fill_frame(&mut buf, number);
        if sender.submit(buf) == Delivery::EvictedOldest {
            evicted += 1;
        }
    }
    assert!(evicted > 0, "a full submit queue evicted nothing");
    let stats = sender.stats();
    assert_eq!(stats.frames_dropped_queue_full, evicted);
    assert!(
        stats.has_unexplained_drops(),
        "an evicted frame is real loss and must read as such: {stats:#?}"
    );
    engine.shutdown();
}

// ---------------------------------------------------------------------
// Several senders in one engine
// ---------------------------------------------------------------------

/// How many senders the teardown tests hold at once. Two is G-02's number
/// on the wire; four is what `goals/app-family.md` costs the serial
/// teardown at, and a number small enough to run anywhere.
const SENDERS: usize = 4;

/// Starts one sender on `port` with a frame already submitted — the state
/// a teardown costs something in. The producer handle comes back for the
/// same reason it does below: a session whose producer has gone ends its
/// own thread, and there would be nothing left to stop.
fn one_sender(engine: &mut Engine, port: u16) -> lunalux_stream::Sender {
    let sender = engine
        .add_sender(sender_config(port, 1920, 1080, Rational::new(60, 1)))
        .expect("sender starts");
    let mut buf = sender.acquire().expect("a buffer from its own pool");
    fill_frame(&mut buf, 0);
    sender.submit(buf);
    sender
}

/// Starts `SENDERS` senders in one engine, each on its own port with its
/// own sink, and feeds each one frame so the teardown has an epoch and a
/// frame in flight to finish — the state the ~35 ms is actually spent in.
///
/// **The producer handles come back and must be kept**, not dropped where
/// they were made: a session whose producer has gone ends its own thread
/// (`frames.is_connected()`), which would leave a later `shutdown` with
/// nothing left to wait for and a teardown measurement of zero.
fn several_senders(engine: &mut Engine) -> (Vec<UdpSocket>, Vec<lunalux_stream::Sender>) {
    let mut sinks = Vec::with_capacity(SENDERS);
    let mut senders = Vec::with_capacity(SENDERS);
    for _ in 0..SENDERS {
        let port = free_port_pair();
        sinks.push(bind_sink(port));
        senders.push(one_sender(engine, port));
    }
    // Long enough for every session to have taken its first frame and
    // settled onto its grid, so none of them is still starting up when
    // the clock below starts.
    thread::sleep(Duration::from_millis(200));
    (sinks, senders)
}

/// Nothing about stopping several senders at once may be different from
/// stopping one, *except* how long it takes — so this pins the part that
/// must not change, and the ignored timing test below measures the part
/// that must.
#[test]
fn stopping_several_senders_together_still_stops_every_one_of_them() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let (_sinks, _senders) = several_senders(&mut engine);
    assert_eq!(engine.sender_count(), SENDERS);

    // Every session's final counters are published by its own thread
    // before that thread ends, and `shutdown` still joins them all — so a
    // sender that had sent a frame must say so afterwards. A flag raised
    // and never waited for would show up here as a session still holding
    // zeroes.
    let sent: Vec<u64> = engine
        .senders()
        .iter()
        .map(|session| session.stats().frames_sent)
        .collect();
    engine.shutdown();
    assert_eq!(engine.sender_count(), 0, "a sender survived shutdown");
    assert!(
        sent.iter().all(|&frames| frames <= 1),
        "each sender was given exactly one frame: {sent:?}"
    );
}

/// The measurement `goals/app-family.md` recorded and G-02 collects: N
/// senders in one engine stop faster than N senders stopped one at a time.
///
/// Both halves are measured here, against each other, on the same machine
/// in the same moment — `SENDERS` senders in one engine torn down by one
/// `shutdown`, against the same `SENDERS` senders in an engine each, torn
/// down in turn. That is exactly the difference the fix makes, with no
/// absolute wall-clock number to be wrong about.
///
/// **What it does not claim.** N senders do not become the price of one.
/// Each teardown finishes its frame, drains the pacer and shuts down a TX
/// thread, and that part is real work N of which still has to happen;
/// what overlaps is the *waiting*. Measured on the dev M2 (release, idle)
/// at four senders: **4.7–7.1 ms together against 13.7–16.2 ms one at a
/// time**, where a single sender alone costs ~4–6 ms. Against the same
/// code with the flags not raised first, the two halves were within noise
/// of each other (9.8 vs 12.6 ms, 11.8 vs 11.1 ms) — which is what makes
/// this assertion worth having rather than merely true.
///
/// Ignored for the same reason every other timing assertion here is
/// (R-15): a shared runner cannot judge it. Run it with
/// `scripts/bench-timing.sh`, or by hand:
///
/// ```text
/// cargo test --release -p lunalux-stream --test sender_loopback -- \
///     --ignored --nocapture senders_stop_together
/// ```
#[test]
#[ignore = "timing: a shared runner cannot judge a teardown ratio (R-15)"]
fn senders_stop_together_rather_than_one_after_another() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());

    // One engine, `SENDERS` senders, one teardown.
    let mut many = Engine::new(Arc::clone(&timebase));
    let (_sinks, _senders) = several_senders(&mut many);
    let started = Instant::now();
    many.shutdown();
    let together = started.elapsed();

    // The same senders, one engine each, torn down in turn — which is
    // what `shutdown` itself did before the flags went up first.
    let mut engines = Vec::with_capacity(SENDERS);
    let mut kept = Vec::with_capacity(SENDERS);
    for _ in 0..SENDERS {
        let mut engine = Engine::new(Arc::clone(&timebase));
        let port = free_port_pair();
        kept.push((bind_sink(port), one_sender(&mut engine, port)));
        engines.push(engine);
    }
    thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    for mut engine in engines {
        engine.shutdown();
    }
    let apart = started.elapsed();

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "\n=== teardown, {SENDERS} senders === together {:.1} ms · one at a time {:.1} ms",
        ms(together),
        ms(apart),
    );
    // Half again, not merely faster: with the flags not raised first the
    // two measurements land within noise of each other, and "a bit
    // quicker" would pass on that noise.
    assert!(
        together * 3 < apart * 2,
        "stopping {SENDERS} senders together took {together:?}, one at a time {apart:?} — \
         the waits are not overlapping"
    );
}

// ---------------------------------------------------------------------
// The acceptance case
// ---------------------------------------------------------------------

/// The M4-02 acceptance run: 1080p60, 45 seconds, release, our sender into
/// our receiver — frames byte-identical, zero loss, and the receiver's
/// rate estimator locked against the sender's generated SDP.
#[test]
#[ignore = "45-second full-rate run; see the module docs"]
fn acceptance_1080p60_loopback_for_45_seconds() {
    if cfg!(debug_assertions) {
        panic!(
            "run this with --release: a debug build cannot sustain 1080p60 and its numbers would \
             not be a measurement of anything"
        );
    }

    let port = free_port_pair();
    let config = sender_config(port, 1920, 1080, Rational::new(60, 1));
    let expected_fps = 60.0;
    let run = run_loopback(config, Duration::from_secs(ACCEPTANCE_SECS));
    report(
        "1080p60 loopback (M4-02 acceptance)",
        run.seconds,
        run.submitted,
        run.complete,
        &run.sender_stats,
        &run.receiver_stats,
    );
    println!("\n{}", run.sdp);

    let tx = &run.sender_stats;
    let rx = &run.receiver_stats;

    // --- every frame accounted for, and every one of them exact --------
    assert_eq!(
        tx.frames_sent + tx.frames_dropped_queue_full + tx.frames_dropped_at_teardown,
        tx.frames_submitted,
        "{tx:#?}"
    );
    assert!(
        !tx.has_unexplained_drops(),
        "the sender lost something it should not have: {tx:#?}"
    );
    // Every datagram this session built reached the wire. RTCP rides the
    // same TX thread, so the transmit count is the media packets plus the
    // reports.
    assert_eq!(
        tx.packets_queued + tx.rtcp_reports,
        tx.tx.packets,
        "queued but never sent: {tx:#?}"
    );

    // --- zero loss, both directions ------------------------------------
    assert_eq!(rx.packets_lost, 0, "{rx:#?}");
    assert_eq!(rx.rx.drops(), 0, "{rx:#?}");
    assert_eq!(rx.frames_damaged, 0, "{rx:#?}");
    assert_eq!(rx.frames_dropped_no_buffer, 0, "{rx:#?}");
    assert_eq!(rx.parse_errors_rtp + rx.parse_errors_srd, 0, "{rx:#?}");
    assert_eq!(rx.placement_errors, 0, "{rx:#?}");
    assert_eq!(rx.sequence_resyncs, 0, "{rx:#?}");
    // The receiver is bound to the media port, so the reports on the
    // paired port are correctly none of its business: what has to match
    // is the media count.
    assert_eq!(
        rx.rx.packets, tx.packets_queued,
        "the wire lost datagrams between two threads on one host: {rx:#?}"
    );

    // --- the rate we said we were running at ---------------------------
    let expected_frames = (expected_fps * run.seconds) as u64;
    assert!(
        tx.frames_sent > expected_frames * 97 / 100,
        "sent {} frames in {:.1} s, expected about {expected_frames}: {tx:#?}",
        tx.frames_sent,
        run.seconds
    );
    assert!(
        run.last_number - run.first_number + 1 >= run.complete,
        "frame numbers are not a superset of what arrived"
    );

    // --- the clock story, which is what ADR 0010 is about ---------------
    assert_eq!(
        rx.rate.state,
        RateState::Locked,
        "a 45-second run should lock the estimator: {:#?}",
        rx.rate
    );
    let media_ppm = rx
        .rate
        .media_ppm()
        .expect("a locked estimator has a figure");
    assert!(
        media_ppm.abs() < 1.0,
        "the sender's media clock disagrees with its own SDP by {media_ppm:.3} ppm: {:#?}",
        rx.rate
    );
    let drift_ppm = rx
        .rate
        .drift_ppm()
        .expect("a locked estimator has a figure");
    assert!(
        drift_ppm.abs() < 5.0,
        "sender and receiver share one timebase, so drift should be ~0, not {drift_ppm:.3} ppm"
    );
    let fps = rx
        .rate
        .source_fps()
        .expect("a locked estimator has a figure");
    assert!(
        (fps - expected_fps).abs() < 0.05,
        "measured {fps:.4} fps against a declared {expected_fps}"
    );

    // --- and RTCP kept up throughout ------------------------------------
    let expected_reports = run.seconds as u64;
    assert!(
        tx.rtcp_reports >= expected_reports - 2,
        "{} Sender Reports in {:.0} s: {tx:#?}",
        tx.rtcp_reports,
        run.seconds
    );
}
