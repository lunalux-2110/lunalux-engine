//! A whole receiver session at full 1080p60 rate, over loopback.
//!
//! `lunalux-net`'s own throughput harness (M2-06, `rx_throughput.rs`) proves
//! the RX thread can take 1080p60 off a socket. It says nothing about the
//! half of the pipeline that M2-HW-01 was actually running: `probe live`
//! drives a whole [`Engine`] session, so every datagram is also parsed as
//! RTP, parsed as an SRD payload, and copied into a frame buffer — on one
//! more thread, behind a bounded queue, at 259,200 packets per second.
//!
//! This is that path, with the hardware taken out of it:
//!
//! ```text
//!   packetize 1080p60 once ─▶ paced sender ─▶ loopback ─▶ Engine session ─▶ frames
//! ```
//!
//! Unlike `live_loopback.rs`, which sends five frames and checks every byte,
//! this sends thousands and checks that *nothing is lost* — the two together
//! cover correctness and rate without either paying for the other.
//!
//! # Running it
//!
//! ```text
//! cargo test --release -p lunalux-stream --test session_throughput -- --ignored --nocapture
//! ```
//!
//! **Always `--release`.** The report prints the build profile, because the
//! M2-HW-01 artifacts never recorded theirs. `LUNALUX_SESSION_BENCH_SECS`
//! shortens the run while iterating.
//!
//! **One full-rate harness at a time.** `cargo test` runs test binaries in
//! parallel, and two of these on one machine measure each other rather than
//! the receiver — loudly enough to look like a real regression. Run this
//! and `lunalux-net`'s `rx_throughput` as separate commands, as above.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_net::ThreadReservation;
use lunalux_stream::{
    DrainSnapshot, Engine, FrameIntegrity, ReceiverConfig, SessionStatsSnapshot, STALL_THRESHOLD,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};

// ---------------------------------------------------------------------
// The stream: a real 1080p60 4:2:2 10-bit flow
// ---------------------------------------------------------------------

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x2110_0060;
const FPS: u32 = 60;

/// 90 kHz RTP clock over 60 fps.
const TICKS_PER_FRAME: u32 = st2110_core::VIDEO_RTP_CLOCK_HZ / FPS;

/// Payload budget giving the ~1220 B datagrams a real 2110 sender emits:
/// 2 bytes of extended sequence number + a 6-byte SRD header + 1200 pixel
/// bytes, which divides a 4800-byte row into exactly 4 packets.
const PAYLOAD_BUDGET: usize = 1208;

/// 4 packets per row x 1080 rows.
const PACKETS_PER_FRAME: usize = 4320;

/// The rate this whole test exists to sustain.
const PPS_1080P60: u64 = PACKETS_PER_FRAME as u64 * FPS as u64;

const ACCEPTANCE_SECS: u64 = 60;

/// Datagrams emitted back-to-back before the pacer re-checks the clock.
const SEND_BURST: u64 = 128;

/// How long the consumer keeps draining after the sender stops.
const DRAIN_SETTLE: Duration = Duration::from_millis(750);

fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug (WARNING: not a valid throughput measurement)"
    } else {
        "release"
    }
}

fn bench_seconds() -> u64 {
    match std::env::var("LUNALUX_SESSION_BENCH_SECS") {
        Ok(raw) => raw.parse().unwrap_or(ACCEPTANCE_SECS),
        Err(_) => ACCEPTANCE_SECS,
    }
}

/// Busy-loop threads to run against the session, so the scheduler has to
/// choose between it and something else.
///
/// One per core by default. M2-HW-01's loaded scenario used six busy
/// *processes*, and M2-06 reproduced its receive-side collapse that way;
/// this is the same idea aimed one layer up, at the thread that drains the
/// RX queue.
fn load_threads() -> usize {
    match std::env::var("LUNALUX_SESSION_BENCH_LOAD") {
        Ok(raw) => raw.parse().unwrap_or(0),
        Err(_) => thread::available_parallelism().map_or(2, |n| n.get()),
    }
}

/// Occupy `count` cores until the returned flag is set.
///
/// Deliberately dumb: a tight integer loop with no syscalls and no memory
/// traffic worth speaking of, so what it competes for is CPU time and
/// nothing else. A `black_box` keeps the optimiser from noticing that the
/// arithmetic is pointless.
fn spawn_load(count: usize, stop: &Arc<AtomicBool>) -> Vec<thread::JoinHandle<()>> {
    (0..count)
        .map(|_| {
            let stop = Arc::clone(stop);
            thread::spawn(move || {
                let mut x = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..4096 {
                        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    }
                    std::hint::black_box(x);
                }
            })
        })
        .collect()
}

/// A frame whose every byte is derived from its offset, so a spot check
/// anywhere in a delivered frame proves the pixels landed where they
/// belonged rather than merely arriving.
fn frame_bytes() -> Vec<u8> {
    let len = scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry");
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761) as u8)
        .collect()
}

fn expected_byte(offset: usize) -> u8 {
    (offset as u32).wrapping_mul(2_654_435_761) as u8
}

/// Packetize one frame once, into ready-to-send datagrams.
///
/// The SRD headers describe row and offset, which are identical in every
/// frame of a fixed-geometry stream, so this is built once and replayed:
/// only the sequence number and RTP timestamp change per send. Doing the
/// packetization inside the send loop would make the *sender* the thing
/// under test, which at 259k pkt/s it would comfortably become.
fn packetize_one_frame() -> Vec<Vec<u8>> {
    let pixels = frame_bytes();
    let mut packetizer =
        Packetizer::new(WIDTH, HEIGHT, false, &pixels, PAYLOAD_BUDGET).expect("packetizer");
    let mut payload = vec![0u8; PAYLOAD_BUDGET];
    let mut packets = Vec::with_capacity(PACKETS_PER_FRAME);

    // A placeholder, not a sequence: every packet's ext-seq field is
    // overwritten from the real 32-bit counter at send time (see the
    // `packet[12..14]` write below), which is what makes replaying one
    // built frame sound.
    while let Some(built) = packetizer
        .next_into(0, &mut payload)
        .expect("payload fits its budget")
    {
        let header = RtpHeader {
            marker: built.is_last,
            payload_type: PAYLOAD_TYPE,
            sequence_number: 0, // patched per send
            timestamp: 0,       // patched per send
            ssrc: SSRC,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let mut packet = vec![0u8; 1500];
        let len = st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
            .expect("RTP packet fits");
        packet.truncate(len);
        packets.push(packet);
    }

    assert_eq!(
        packets.len(),
        PACKETS_PER_FRAME,
        "1080p60 at a {PAYLOAD_BUDGET}-byte budget should be exactly {PACKETS_PER_FRAME} packets"
    );
    packets
}

// ---------------------------------------------------------------------
// The sender
// ---------------------------------------------------------------------

/// Wait until `target` has elapsed since `start`, sleeping the bulk and
/// spinning the last stretch (macOS `thread::sleep` overshoots by enough to
/// make the sender the bottleneck otherwise).
fn pace_until(start: Instant, target: Duration) {
    const SPIN_TAIL: Duration = Duration::from_micros(150);
    loop {
        let elapsed = start.elapsed();
        if elapsed >= target {
            return;
        }
        let remaining = target - elapsed;
        if remaining > SPIN_TAIL {
            thread::sleep(remaining - SPIN_TAIL);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Replay `template` at 1080p60 rate for `seconds`, with a correct 32-bit
/// extended sequence number and a per-frame RTP timestamp.
///
/// The receiver reconstructs sequence as `(ext_seq_num << 16) | rtp_seq`
/// (`st2110_core::reassemble::ext_seq`), so both halves have to be driven or
/// every wrap of the 16-bit RTP field would look like catastrophic loss.
fn run_sender(target: SocketAddrV4, template: &[Vec<u8>], seconds: u64, offered: &AtomicU64) {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    socket.connect(target).expect("connect sender");

    let total = PPS_1080P60 * seconds;
    let nanos_per_packet = 1_000_000_000.0 / PPS_1080P60 as f64;
    let mut packet = vec![0u8; 1500];

    let start = Instant::now();
    let mut sent: u64 = 0;
    while sent < total {
        pace_until(
            start,
            Duration::from_nanos((sent as f64 * nanos_per_packet) as u64),
        );
        let burst = SEND_BURST.min(total - sent);
        for _ in 0..burst {
            let index = (sent as usize) % PACKETS_PER_FRAME;
            let frame = (sent / PACKETS_PER_FRAME as u64) as u32;
            let template = &template[index];
            packet[..template.len()].copy_from_slice(template);

            let seq32 = sent as u32;
            // RTP header: sequence number at 2..4, timestamp at 4..8.
            packet[2..4].copy_from_slice(&(seq32 as u16).to_be_bytes());
            packet[4..8].copy_from_slice(&frame.wrapping_mul(TICKS_PER_FRAME).to_be_bytes());
            // 2110-20 payload header: the high half of the extended
            // sequence number, immediately after the 12-byte RTP header.
            packet[12..14].copy_from_slice(&((seq32 >> 16) as u16).to_be_bytes());

            if socket.send(&packet[..template.len()]).is_ok() {
                offered.fetch_add(1, Ordering::Relaxed);
            }
            sent += 1;
        }
    }
}

// ---------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------

struct SessionReport {
    elapsed: Duration,
    offered: u64,
    frames_seen: u64,
    frames_complete: u64,
    frames_damaged: u64,
    /// Busy-loop threads that were competing with the session for CPU, if
    /// any: the difference between "does it keep up" and "does it keep up
    /// on a machine that is doing something else".
    load_threads: usize,
    queue_capacity: usize,
    thread_policy: Option<ThreadReservation>,
    stats: SessionStatsSnapshot,
    /// Kept beside `stats` rather than inside it: what the session thread
    /// did with its time is a fact about this machine, not about the
    /// stream, and `SessionStatsSnapshot` stays a function of the stream.
    drain: DrainSnapshot,
}

impl SessionReport {
    fn offered_pps(&self) -> f64 {
        self.offered as f64 / self.elapsed.as_secs_f64()
    }

    /// Datagrams the sender put on the socket that the RX thread never saw.
    fn kernel_loss(&self) -> u64 {
        self.offered.saturating_sub(self.stats.rx.received())
    }

    fn expected_frames(&self) -> u64 {
        self.offered / PACKETS_PER_FRAME as u64
    }
}

impl fmt::Display for SessionReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.stats;
        writeln!(f, "--- lunalux-stream session throughput (loopback) ---")?;
        writeln!(f, "build profile:      {}", build_profile())?;
        writeln!(
            f,
            "shape:              {WIDTH}x{HEIGHT}@{FPS}, {PACKETS_PER_FRAME} pkt/frame, \
             {PPS_1080P60} pkt/s target"
        )?;
        writeln!(f, "elapsed:            {:.2} s", self.elapsed.as_secs_f64())?;
        writeln!(
            f,
            "competing load:     {} busy threads on {} cores",
            self.load_threads,
            thread::available_parallelism().map_or(0, |n| n.get())
        )?;
        writeln!(
            f,
            "offered:            {} pkt ({:.0} pkt/s)",
            self.offered,
            self.offered_pps()
        )?;
        writeln!(
            f,
            "off the socket:     {} pkt (kernel loss {})",
            s.rx.received(),
            self.kernel_loss()
        )?;
        writeln!(
            f,
            "rx app loss:        {} (pool {}, queue {}, truncated {})",
            s.rx.drops(),
            s.rx.drops_pool_exhausted,
            s.rx.drops_queue_full,
            s.rx.truncated
        )?;
        writeln!(f, "packets placed:     {}", s.packets_placed)?;
        writeln!(
            f,
            "packets lost:       {} ({} loss events)",
            s.packets_lost, s.loss_events
        )?;
        writeln!(
            f,
            "parse errors:       rtp {} / srd {} / placement {}",
            s.parse_errors_rtp, s.parse_errors_srd, s.placement_errors
        )?;
        writeln!(
            f,
            "frames:             {} completed, {} damaged ({} at teardown), \
             {} dropped (consumer {}, no buffer {}, partial start {})",
            s.frames_completed,
            s.frames_damaged,
            s.frames_damaged_at_teardown,
            s.frames_dropped_consumer + s.frames_dropped_no_buffer + s.frames_dropped_partial_start,
            s.frames_dropped_consumer,
            s.frames_dropped_no_buffer,
            s.frames_dropped_partial_start
        )?;
        writeln!(
            f,
            "delivered:          {} frames ({} complete, {} damaged), {} expected",
            self.frames_seen,
            self.frames_complete,
            self.frames_damaged,
            self.expected_frames()
        )?;
        writeln!(f, "sequence resyncs:   {}", s.sequence_resyncs)?;
        let d = &self.drain;
        writeln!(
            f,
            "session thread:     {:.1}% busy over {} drain passes, scheduled {}",
            100.0 * d.duty_cycle(self.elapsed).unwrap_or(0.0),
            d.iterations,
            match self.thread_policy {
                Some(p) => format!(
                    "{} µs per {} µs period (constraint {} µs)",
                    p.computation_ns / 1_000,
                    p.period_ns / 1_000,
                    p.constraint_ns / 1_000
                ),
                None => "at ordinary priority".to_string(),
            }
        )?;
        writeln!(
            f,
            "  stalls (>{} ms):    {} (worst {:.2} ms, mean {:.2} ms, {:.3}% of the run)",
            STALL_THRESHOLD.as_millis(),
            d.stalls,
            d.stall_max_ns as f64 / 1e6,
            d.mean_stall_ns().unwrap_or(0) as f64 / 1e6,
            100.0 * d.stall_total_ns as f64 / self.elapsed.as_nanos().max(1) as f64
        )?;
        writeln!(
            f,
            "  rx queue high-water:{} of {} packets",
            d.queue_depth_max, self.queue_capacity
        )?;
        write!(
            f,
            "  frame handoff:      worst {:.1} µs, mean {:.1} µs over {} frames",
            d.frame_handoff_max_ns as f64 / 1e3,
            d.mean_frame_handoff_ns().unwrap_or(0) as f64 / 1e3,
            d.frame_handoffs
        )
    }
}

// ---------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------

/// A loopback port nothing else is using. Bound and released, which leaves
/// a small race the session below simply loses noisily if it is unlucky.
fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind for a free port")
        .local_addr()
        .expect("local_addr")
        .port()
}

fn sdp(port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=session-throughput\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP {PAYLOAD_TYPE}\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
         height={HEIGHT}; exactframerate={FPS}\r\n"
    )
}

fn run_session_bench(seconds: u64, load: usize) -> SessionReport {
    let template = packetize_one_frame();

    let port = free_port();
    let parsed = lunalux_sdp::parse(&sdp(port)).expect("parse sdp");
    let config = ReceiverConfig::from_stream_description(&parsed.description).expect("config");
    let queue_capacity = config.packet_queue_capacity;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine.add_receiver(config).expect("add receiver");
    let thread_policy = receiver.thread_policy();
    // Taken before the `Receiver` is consumed for its frame queue, and
    // outlives the session, so the drain figures survive teardown exactly
    // as the counters do.
    let session_stats = engine
        .session(receiver.id())
        .expect("the session just started")
        .stats_handle();
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);

    // A real consumer on its own thread, taking frames as fast as they come
    // and spot-checking each one — cheap enough not to become the
    // bottleneck, strong enough that misplaced pixels cannot pass.
    let stop = Arc::new(AtomicBool::new(false));
    let consumer_stop = Arc::clone(&stop);
    let frames = receiver.into_frames();
    let consumer = thread::spawn(move || {
        let mut seen = 0u64;
        let mut complete = 0u64;
        let mut damaged = 0u64;
        while !consumer_stop.load(Ordering::Relaxed) {
            let Some(frame) = frames.recv_timeout(Duration::from_millis(20)) else {
                continue;
            };
            seen += 1;
            match frame.integrity {
                FrameIntegrity::Complete => {
                    complete += 1;
                    // Spot-check a complete frame: first, last, and a few
                    // interior offsets across different rows.
                    let len = frame.data.len();
                    for offset in [0, 1, len / 3, len / 2, len - 2, len - 1] {
                        assert_eq!(
                            frame.data[offset],
                            expected_byte(offset),
                            "frame {} byte {offset} is wrong: pixels landed in the wrong place",
                            frame.index
                        );
                    }
                }
                FrameIntegrity::Damaged { .. } => damaged += 1,
            }
        }
        (seen, complete, damaged)
    });

    // The competing load starts before the stream does, so the scheduler
    // has already made its mind up about who runs where by the time the
    // first packet lands.
    let load_stop = Arc::new(AtomicBool::new(false));
    let loaders = spawn_load(load, &load_stop);
    thread::sleep(Duration::from_millis(50));

    let offered = Arc::new(AtomicU64::new(0));
    let sender_offered = Arc::clone(&offered);
    let started = Instant::now();
    let sender = thread::spawn(move || run_sender(target, &template, seconds, &sender_offered));
    sender.join().expect("sender thread");
    let elapsed = started.elapsed();

    thread::sleep(DRAIN_SETTLE);
    stop.store(true, Ordering::Relaxed);
    load_stop.store(true, Ordering::Relaxed);
    let (frames_seen, frames_complete, frames_damaged) = consumer.join().expect("consumer thread");
    for loader in loaders {
        loader.join().expect("load thread");
    }

    let stats = engine
        .shutdown()
        .pop()
        .map(|(_, snapshot)| snapshot)
        .expect("one session");

    SessionReport {
        elapsed,
        offered: offered.load(Ordering::Relaxed),
        frames_seen,
        frames_complete,
        frames_damaged,
        load_threads: load,
        queue_capacity,
        thread_policy,
        stats,
        drain: session_stats.drain(),
    }
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

/// A whole session — RX thread, session thread, reassembly, delivery —
/// sustaining a real 1080p60 flow with nothing lost.
///
/// This is the M2-06 acceptance criterion applied to the pipeline
/// M2-HW-01 was actually running, rather than to `lunalux-net` alone.
#[test]
#[ignore = "full-rate: runs for a minute at 259k pkt/s; run with --ignored"]
fn a_session_sustains_1080p60_without_loss() {
    let report = run_session_bench(bench_seconds(), 0);
    println!("{report}");
    assert_nothing_was_lost(&report);
}

/// The same flow, on a machine that is busy — one CPU-bound thread per
/// core competing with the session for time.
///
/// This is the M2-10 harness. An idle machine cannot reproduce what M2-09
/// measured on hardware: with the receive path itself clean, the only
/// packets still being lost were `drops_queue_full`, the bounded RX →
/// session queue overflowing while the session thread was not running.
/// That is a scheduling failure, and a scheduling failure needs something
/// to compete with before it will show itself.
///
/// It is a *stronger* test than the hardware run it stands in for: the
/// bench machine was not running eight busy threads.
#[test]
#[ignore = "full-rate: runs for a minute at 259k pkt/s under load; run with --ignored"]
fn a_session_sustains_1080p60_on_a_busy_machine() {
    let load = load_threads();
    assert!(
        load > 0,
        "this test measures contention; LUNALUX_SESSION_BENCH_LOAD=0 makes it the idle one"
    );
    let report = run_session_bench(bench_seconds(), load);
    println!("{report}");

    assert_nothing_was_lost(&report);
    assert_eq!(
        report.stats.rx.drops_queue_full, 0,
        "the session thread stopped draining the RX queue for long enough to overflow it:\n\
         {report}"
    );
}

/// Every way this pipeline is allowed to notice a problem, asserted to be
/// silent. Shared so the idle and loaded runs cannot drift apart.
fn assert_nothing_was_lost(report: &SessionReport) {
    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release:\n{report}");
    }
    assert!(
        report.drain.iterations > 0,
        "the session thread never ran at all:\n{report}"
    );
    assert!(
        report.offered_pps() >= PPS_1080P60 as f64 * 0.98,
        "the sender never reached 1080p60 rate ({:.0} of {PPS_1080P60} pkt/s), so this run \
         proves nothing about the receiver:\n{report}",
        report.offered_pps()
    );

    let s = &report.stats;
    assert_eq!(s.rx.recv_errors, 0, "{report}");
    assert_eq!(
        s.rx.drops(),
        0,
        "the RX thread had to throw packets away:\n{report}"
    );
    assert_eq!(
        report.kernel_loss(),
        0,
        "datagrams died in the kernel socket buffer — the M2-HW-01 pathology:\n{report}"
    );
    assert_eq!(
        s.packets_lost, 0,
        "the session saw sequence gaps:\n{report}"
    );
    assert_eq!(s.parse_errors_rtp, 0, "{report}");
    assert_eq!(s.parse_errors_srd, 0, "{report}");
    assert_eq!(s.placement_errors, 0, "{report}");
    assert_eq!(s.sequence_resyncs, 0, "{report}");
    assert_eq!(
        s.frames_dropped_no_buffer, 0,
        "the frame pool ran dry:\n{report}"
    );

    // Every frame the sender completed must have been assembled whole. The
    // final frame is still in flight when the sender stops, and teardown
    // reports it as damaged rather than pretending — hence the tolerance of
    // exactly one.
    let expected = report.expected_frames();
    assert!(
        s.frames_completed + 1 >= expected,
        "only {} of {expected} frames completed:\n{report}",
        s.frames_completed
    );
    // The join transient's own cost lands in frames_damaged_at_join
    // (M4-15), not here, so this no longer needs the tolerance the join
    // used to require on top of the teardown frame.
    assert_eq!(
        s.frames_damaged, 0,
        "frames were damaged in flight, not just at teardown or at join:\n{report}"
    );
}

/// The instrument itself, at a rate anyone can run: the drain figures must
/// be populated by an ordinary short session, or the numbers the loaded run
/// reports would be measuring nothing.
#[test]
#[ignore = "full-rate: brief, but still sends at 259k pkt/s; run with --ignored"]
fn the_drain_instrument_reports_what_the_session_thread_did() {
    let report = run_session_bench(2, 0);
    println!("{report}");
    let d = &report.drain;
    assert!(d.iterations > 0, "no drain passes recorded:\n{report}");
    assert!(d.busy_ns > 0, "no busy time recorded:\n{report}");
    assert!(
        d.duty_cycle(report.elapsed).is_some_and(|c| c < 1.0),
        "a duty cycle at or above 1.0 is not a measurement, it is a bug:\n{report}"
    );
    assert!(
        d.frame_handoffs > 0 && d.frame_handoff_max_ns > 0,
        "frames were delivered but no handoff was timed:\n{report}"
    );
    assert!(
        d.queue_depth_max > 0,
        "the RX queue never had a packet in it when the session looked:\n{report}"
    );
}
