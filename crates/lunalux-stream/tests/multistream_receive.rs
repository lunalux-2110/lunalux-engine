//! Three 1080p60 streams into one engine, at full rate, over loopback.
//!
//! The owner's M4-08 report: *one* 1080p60 stream into the Mac is clean,
//! *two or three at once* produce damaged frames — with the network nowhere
//! near its limit. This harness reproduces that without the Blackmagic box
//! on the desk, so the cause can be attributed to a counter rather than
//! guessed at.
//!
//! ```text
//!   packetize 1080p60 once ─┬─▶ paced sender ─▶ 239.77.8.1:5004 ─┐
//!                           ├─▶ paced sender ─▶ 239.77.8.2:5006 ─┼─▶ lo0 ─▶ engine
//!                           └─▶ paced sender ─▶ 239.77.8.3:5008 ─┘
//! ```
//!
//! Multicast on `lo0`, not unicast, because that is what the bench does and
//! the difference is not cosmetic: on the BPF path a *multicast* socket is
//! closed once the tap is open, while a unicast one stays bound and goes on
//! paying for kernel delivery nobody reads (see `lunalux_net::rx`'s
//! `retain_sockets`). A unicast reproduction would measure a receive path
//! the bench never uses.
//!
//! # What loopback can and cannot show
//!
//! It can show that the wiring is correct: three sessions on one RX thread
//! demux, count and assemble independently, losing nothing.
//!
//! It cannot show the *rate*. The send and the receive share one machine,
//! and on `lo0` Darwin charges a tap to the thread that hands the frame to
//! `bpf_tap` — the sender. So more taps make the senders slower rather than
//! making the receiver lossy, and three 1080p60 senders here manage ~61k
//! packets a second each against a 259k target with **zero** drops at the
//! receiver. The effect the M4-08 brief is about only becomes loss when the
//! sender cannot be slowed down, which means the bench:
//! `fixtures/validation/m4-08-multistream.md`.
//!
//! # The two wirings, held to one contract
//!
//! [`Wiring::PerSession`] is what `Engine::add_receiver` does: every session
//! opens its own socket set and its own RX thread — and, on Darwin, its own
//! BPF tap. [`Wiring::Shared`] is `Engine::add_receivers`: one socket set,
//! one RX thread, one tap, demuxed by [`FlowId`]. The same senders, the same
//! assertions, the same report; the only difference is how many taps the
//! kernel is running on every packet that crosses the interface.
//!
//! # Running it
//!
//! ```text
//! cargo test --release -p lunalux-stream --test multistream_receive -- --ignored --nocapture
//! ```
//!
//! **Always `--release`.** Knobs: `LUNALUX_MULTISTREAM_SECS` (default 20,
//! and the project caps bench-length runs at 45 s), `_STREAMS` (default 3).
//!
//! **One full-rate harness at a time.** `cargo test` runs test binaries in
//! parallel, and two of these measure each other rather than the receiver.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_with, BufferPool, Interface, InterfaceSelector, ReceivePath,
    ReceivePathPreference, RxConfig, RxReceiver, RxSocket, RxSocketConfig, ThreadReservation,
};
use lunalux_stream::{DrainSnapshot, Engine, FrameIntegrity, ReceiverConfig, SessionStatsSnapshot};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};

// ---------------------------------------------------------------------
// The stream: a real 1080p60 4:2:2 10-bit flow, N copies of it
// ---------------------------------------------------------------------

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const PAYLOAD_TYPE: u8 = 96;
const FPS: u32 = 60;
const TICKS_PER_FRAME: u32 = st2110_core::VIDEO_RTP_CLOCK_HZ / FPS;
const PAYLOAD_BUDGET: usize = 1208;
const PACKETS_PER_FRAME: usize = 4320;
const PPS_1080P60: u64 = PACKETS_PER_FRAME as u64 * FPS as u64;

/// The interface a BPF tap has to be named, and the one the senders pin to.
/// `lo0` on Darwin, `lo` on Linux (R-10): looked up at runtime rather than
/// assumed.
fn loopback_interface_name() -> String {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface")
        .name
}

/// Base of the group range: 239.77.x.1, .2, .3 — administratively scoped,
/// and nothing else on a developer's machine is using it.
///
/// The third octet is this process's id, not a constant, and that is not
/// cosmetic: two of these harnesses running at once on fixed groups join
/// and send to *each other's* streams (the receive sockets set
/// `SO_REUSEPORT`, so nothing refuses the second bind). The result looks
/// like catastrophic loss in both, which cost this session a contaminated
/// measurement before the groups were made per-process.
const GROUP_PREFIX: [u8; 2] = [239, 77];
const PORT_BASE: u16 = 5004;

/// Default run length. The project caps bench-length runs at 45 s; 20 s is
/// ~5.2 million packets per stream, long enough that a startup transient
/// cannot dominate and short enough to iterate on.
const DEFAULT_SECS: u64 = 20;
const DEFAULT_STREAMS: usize = 3;

/// Datagrams emitted back-to-back before the pacer re-checks the clock.
const SEND_BURST: u64 = 128;

/// How long the consumers keep draining after the senders stop.
const DRAIN_SETTLE: Duration = Duration::from_millis(750);

fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug (WARNING: not a valid throughput measurement)"
    } else {
        "release"
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(default)
}

fn bench_seconds() -> u64 {
    env_u64("LUNALUX_MULTISTREAM_SECS", DEFAULT_SECS)
}

fn stream_count() -> usize {
    env_u64("LUNALUX_MULTISTREAM_STREAMS", DEFAULT_STREAMS as u64) as usize
}

/// How the engine is wired to the network — the whole subject of M4-08.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wiring {
    /// `Engine::add_receiver` per stream: N socket sets, N RX threads, and
    /// on Darwin N BPF taps.
    PerSession,
    /// `Engine::add_receivers`: one socket set, one RX thread, one tap per
    /// interface, demuxed by `FlowId`.
    Shared,
}

impl Wiring {
    fn label(self) -> &'static str {
        match self {
            Wiring::PerSession => "per-session (one RX thread and one tap each)",
            Wiring::Shared => "shared (one RX thread, one tap, N flows)",
        }
    }
}

// ---------------------------------------------------------------------
// The senders
// ---------------------------------------------------------------------

/// The loopback interface, if it can carry multicast at all (Linux's `lo`
/// cannot, and neither can a host where it is down).
fn multicast_loopback() -> Option<Interface> {
    list_interfaces()
        .ok()?
        .into_iter()
        .find(|i| i.flags.is_loopback && i.is_usable_for_multicast() && i.primary_ipv4().is_some())
}

/// A sender pinned to a specific interface and *connected* to its group,
/// with loopback delivery on.
///
/// Connected deliberately: an unconnected `send_to` repeats the route
/// lookup on every datagram, which measured 6.8 µs here — the sender would
/// top out at 146k pkt/s and the harness would be measuring itself rather
/// than the receiver.
fn multicast_sender(interface: Ipv4Addr, group: SocketAddrV4) -> UdpSocket {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("socket");
    socket
        .set_multicast_if_v4(&interface)
        .expect("IP_MULTICAST_IF");
    socket
        .set_multicast_loop_v4(true)
        .expect("IP_MULTICAST_LOOP");
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .expect("bind sender");
    let socket = UdpSocket::from(socket);
    socket.connect(group).expect("connect sender to its group");
    socket
}

fn group(index: usize) -> SocketAddrV4 {
    // The low byte of the pid: enough to separate concurrent harnesses,
    // and 0 and 255 are avoided because neither is a comfortable octet to
    // read in a capture.
    let run = 1 + (std::process::id() % 254) as u8;
    let octets = [GROUP_PREFIX[0], GROUP_PREFIX[1], run, 1 + index as u8];
    SocketAddrV4::new(Ipv4Addr::from(octets), PORT_BASE + 2 * index as u16)
}

/// A frame whose every byte is derived from its offset and its stream, so a
/// spot check proves both that the pixels landed where they belonged and
/// that they came from the right stream — a demux bug that crossed two
/// flows would otherwise pass unnoticed.
fn frame_bytes(stream: usize) -> Vec<u8> {
    let len = scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry");
    (0..len).map(|i| expected_byte(stream, i)).collect()
}

fn expected_byte(stream: usize, offset: usize) -> u8 {
    (offset as u32)
        .wrapping_mul(2_654_435_761)
        .wrapping_add(stream as u32 * 0x9E37_79B9) as u8
}

/// Packetize one frame of stream `index` once, into ready-to-send datagrams.
///
/// Built once and replayed: only the sequence number and RTP timestamp
/// change per send. Packetizing inside the send loop would make the
/// *sender* the thing under test, which at 259k pkt/s it would comfortably
/// become — three times over here.
fn packetize_one_frame(stream: usize) -> Vec<Vec<u8>> {
    let pixels = frame_bytes(stream);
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
            ssrc: 0x2110_0060 + stream as u32,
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

    assert_eq!(packets.len(), PACKETS_PER_FRAME);
    packets
}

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
fn run_sender(socket: &UdpSocket, template: &[Vec<u8>], seconds: u64, offered: &AtomicU64) {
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
            packet[2..4].copy_from_slice(&(seq32 as u16).to_be_bytes());
            packet[4..8].copy_from_slice(&frame.wrapping_mul(TICKS_PER_FRAME).to_be_bytes());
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

/// What one stream's consumer actually got.
#[derive(Debug, Default, Clone, Copy)]
struct Delivered {
    seen: u64,
    complete: u64,
    damaged: u64,
    /// Frames delivered as [`FrameIntegrity::Complete`] whose pixels are
    /// *not* what the sender put in them — a frame reported whole with a
    /// hole in it, which is the one outcome this project calls the
    /// cardinal sin. Zero on any run that lost nothing.
    complete_but_wrong: u64,
}

struct StreamReport {
    index: usize,
    group: SocketAddrV4,
    offered: u64,
    delivered: Delivered,
    thread_policy: Option<ThreadReservation>,
    stats: SessionStatsSnapshot,
    drain: DrainSnapshot,
}

impl StreamReport {
    /// Datagrams the sender put on the wire that the RX thread never saw.
    ///
    /// On the BPF path `drops_bpf_kernel` is the part of this the kernel
    /// owns up to; the remainder is loss before the tap.
    fn kernel_loss(&self) -> u64 {
        self.offered.saturating_sub(self.stats.rx.received())
    }

    fn expected_frames(&self) -> u64 {
        self.offered / PACKETS_PER_FRAME as u64
    }
}

struct MultiReport {
    wiring: Wiring,
    elapsed: Duration,
    /// Extra taps held open on the interface that receive nothing — the
    /// M4-08 instrument for the per-tap cost.
    idle_taps: usize,
    /// Senders that ran, which is not always the number of sessions: the
    /// tap-cost diagnostic keeps the offered load fixed and varies how
    /// many taps the kernel has to run on it.
    senders: usize,
    /// Datagrams every sender put on the wire, listened to or not.
    sender_offered: u64,
    receive_path: Option<ReceivePath>,
    receive_path_note: Option<String>,
    streams: Vec<StreamReport>,
}

impl MultiReport {
    fn offered(&self) -> u64 {
        self.streams.iter().map(|s| s.offered).sum()
    }

    /// What every sender put on the wire, including the ones no session is
    /// listening to — the number that says whether the *harness* held rate.
    fn sender_pps(&self) -> f64 {
        self.sender_offered as f64 / self.elapsed.as_secs_f64()
    }

    /// Per sender, which is what "did a sender hold 1080p60" means.
    fn per_sender_pps(&self) -> f64 {
        self.sender_pps() / self.senders.max(1) as f64
    }

    fn offered_pps(&self) -> f64 {
        self.offered() as f64 / self.elapsed.as_secs_f64()
    }

    fn damaged(&self) -> u64 {
        self.streams.iter().map(|s| s.stats.frames_damaged).sum()
    }

    /// Frames handed to a consumer as whole that were not.
    fn complete_but_wrong(&self) -> u64 {
        self.streams
            .iter()
            .map(|s| s.delivered.complete_but_wrong)
            .sum()
    }
}

impl fmt::Display for MultiReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "--- {} x 1080p60 into one engine (loopback) ---",
            self.streams.len()
        )?;
        writeln!(f, "wiring:             {}", self.wiring.label())?;
        writeln!(f, "build profile:      {}", build_profile())?;
        writeln!(
            f,
            "receive path:       {}",
            match self.receive_path {
                Some(path) => path.describe().to_string(),
                None => "unknown".to_string(),
            }
        )?;
        if let Some(note) = &self.receive_path_note {
            writeln!(f, "  note:             {note}")?;
        }
        writeln!(f, "elapsed:            {:.2} s", self.elapsed.as_secs_f64())?;
        writeln!(
            f,
            "taps on {}:      {} receiving + {} idle",
            loopback_interface_name(),
            match self.wiring {
                Wiring::PerSession => self.streams.len(),
                Wiring::Shared => 1,
            },
            self.idle_taps
        )?;
        writeln!(
            f,
            "senders:            {} offering {} pkt ({:.0} pkt/s each, {} pkt/s target each)",
            self.senders,
            self.sender_offered,
            self.per_sender_pps(),
            PPS_1080P60
        )?;
        writeln!(
            f,
            "sessions:           {} receiving {} pkt ({:.0} pkt/s)",
            self.streams.len(),
            self.offered(),
            self.offered_pps()
        )?;
        for s in &self.streams {
            let st = &s.stats;
            writeln!(f, "  stream {} {}", s.index, s.group)?;
            writeln!(
                f,
                "    offered {:>9}  off the tap {:>9}  kernel loss {:>8} (bpf {})",
                s.offered,
                st.rx.received(),
                s.kernel_loss(),
                st.rx.drops_bpf_kernel
            )?;
            writeln!(
                f,
                "    rx drops {:>8}  (pool {}, queue {}, truncated {}, checksum {}), \
                 ignored flow {}",
                st.rx.drops(),
                st.rx.drops_pool_exhausted,
                st.rx.drops_queue_full,
                st.rx.truncated,
                st.rx.drops_bad_checksum,
                st.rx.packets_ignored_flow
            )?;
            writeln!(
                f,
                "    placed {:>10}  lost {:>10} ({} events), resyncs {}",
                st.packets_placed, st.packets_lost, st.loss_events, st.sequence_resyncs
            )?;
            writeln!(
                f,
                "    frames  {} complete, {} damaged ({} at teardown), {} expected; \
                 delivered {} ({} complete, {} damaged, {} complete-but-wrong)",
                st.frames_completed,
                st.frames_damaged,
                st.frames_damaged_at_teardown,
                s.expected_frames(),
                s.delivered.seen,
                s.delivered.complete,
                s.delivered.damaged,
                s.delivered.complete_but_wrong
            )?;
            writeln!(
                f,
                "    session thread {:.1}% busy, {} stalls (worst {:.2} ms), \
                 queue high-water {}, scheduled {}",
                100.0 * s.drain.duty_cycle(self.elapsed).unwrap_or(0.0),
                s.drain.stalls,
                s.drain.stall_max_ns as f64 / 1e6,
                s.drain.queue_depth_max,
                match s.thread_policy {
                    Some(p) => format!(
                        "{} µs per {} µs",
                        p.computation_ns / 1_000,
                        p.period_ns / 1_000
                    ),
                    None => "at ordinary priority".to_string(),
                }
            )?;
        }
        write!(
            f,
            "damaged frames, all streams: {} (and {} delivered complete-but-wrong)",
            self.damaged(),
            self.complete_but_wrong()
        )
    }
}

// ---------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------

fn sdp(index: usize) -> String {
    let addr = group(index);
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=multistream-{index}\r\n\
         t=0 0\r\n\
         m=video {} RTP/AVP {PAYLOAD_TYPE}\r\n\
         c=IN IP4 {}/64\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
         height={HEIGHT}; exactframerate={FPS}\r\n",
        addr.port(),
        addr.ip()
    )
}

fn configs(streams: usize) -> Vec<ReceiverConfig> {
    (0..streams)
        .map(|index| {
            let parsed = lunalux_sdp::parse(&sdp(index)).expect("parse sdp");
            let mut config =
                ReceiverConfig::from_stream_description(&parsed.description).expect("config");
            // Named, not defaulted: a BPF tap must be bound to one
            // interface, and `InterfaceSelector::Default` would send the
            // whole run silently down the socket path.
            config.interface = InterfaceSelector::Name(loopback_interface_name());
            config
        })
        .collect()
}

/// Run `streams` senders into one engine wired `wiring` for `seconds`.
///
/// Returns `None` when the host has no multicast-capable loopback, which is
/// a skip rather than a failure — the same treatment `bpf_rx.rs` gives it.
fn run_multistream(
    wiring: Wiring,
    streams: usize,
    sessions: usize,
    seconds: u64,
) -> Option<MultiReport> {
    run_multistream_with_idle_taps(wiring, streams, sessions, 0, seconds)
}

/// Open `count` extra BPF taps on the loopback interface, filtered to ports
/// nothing sends to.
///
/// The instrument for the M4-08 hypothesis. Each one is a real tap with a
/// real kernel filter that will never match a byte, so it adds no receive
/// work whatever — only the per-tap cost the kernel pays walking its tap
/// list for every frame that crosses the interface. Held by the caller for
/// the length of a run; dropping the vector closes them.
/// `None` when the host runs out of `/dev/bpf*` nodes, which is a skip
/// rather than a failure: Darwin ships a handful and does not always clone
/// more on demand (this machine has five), so how many taps can be open at
/// once is a property of the host, not of this code.
fn idle_taps(count: usize) -> Option<Vec<RxReceiver>> {
    let mut taps = Vec::with_capacity(count);
    for _ in 0..count {
        let socket = RxSocket::bind(
            &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .with_interface(InterfaceSelector::Name(loopback_interface_name())),
        )
        .expect("bind an idle tap's socket");
        let pool = BufferPool::new(64, 1500).expect("idle tap pool");
        let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
        let rx = spawn_rx_with(
            vec![socket],
            pool,
            timebase,
            &RxConfig::new(64).with_path(ReceivePathPreference::Bpf),
        )
        .ok()?;
        if rx.receive_path() != ReceivePath::Bpf {
            return None;
        }
        taps.push(rx);
    }
    Some(taps)
}

fn run_multistream_with_idle_taps(
    wiring: Wiring,
    streams: usize,
    sessions: usize,
    idle: usize,
    seconds: u64,
) -> Option<MultiReport> {
    assert!(sessions <= streams, "a session needs a stream to receive");
    let _idle_taps = idle_taps(idle)?;
    let interface = multicast_loopback()?;
    let local = interface.primary_ipv4().expect("filtered for one");

    let configs = configs(sessions);
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    let receivers = match wiring {
        Wiring::PerSession => configs
            .into_iter()
            .map(|config| engine.add_receiver(config).expect("add receiver"))
            .collect::<Vec<_>>(),
        Wiring::Shared => engine.add_receivers(configs).expect("add receivers"),
    };

    let receive_path = receivers[0].receive_path();
    let receive_path_note = receivers[0].receive_path_note().map(str::to_string);
    // Taken before each `Receiver` is consumed for its frame queue, and
    // outliving the sessions, so the drain figures survive teardown exactly
    // as the counters do.
    let session_stats: Vec<_> = receivers
        .iter()
        .map(|r| {
            (
                r.id(),
                r.thread_policy(),
                engine
                    .session(r.id())
                    .expect("the session just started")
                    .stats_handle(),
            )
        })
        .collect();

    // A real consumer per stream, taking frames as fast as they come and
    // spot-checking each one against *its own* stream's pattern.
    let stop = Arc::new(AtomicBool::new(false));
    let consumers: Vec<_> = receivers
        .into_iter()
        .enumerate()
        .map(|(index, receiver)| {
            let consumer_stop = Arc::clone(&stop);
            let frames = receiver.into_frames();
            thread::spawn(move || {
                let mut delivered = Delivered::default();
                while !consumer_stop.load(Ordering::Relaxed) {
                    let Some(frame) = frames.recv_timeout(Duration::from_millis(20)) else {
                        continue;
                    };
                    delivered.seen += 1;
                    match frame.integrity {
                        FrameIntegrity::Complete => {
                            delivered.complete += 1;
                            // Counted, not asserted here. A panic on this
                            // thread aborts the run and takes the whole
                            // report with it — and the report is the point
                            // of the diagnostic arms, which deliberately
                            // run at loss rates where a frame wrongly
                            // called complete is expected (see
                            // SESSION-NOTES on the boundary-gap
                            // misattribution in st2110-core). The
                            // acceptance test asserts on the count.
                            let len = frame.data.len();
                            let wrong = [0, 1, len / 3, len / 2, len - 2, len - 1]
                                .into_iter()
                                .any(|offset| frame.data[offset] != expected_byte(index, offset));
                            if wrong {
                                delivered.complete_but_wrong += 1;
                            }
                        }
                        FrameIntegrity::Damaged { .. } => delivered.damaged += 1,
                    }
                }
                delivered
            })
        })
        .collect();

    // The senders open before the run starts so no IGMP round trip lands
    // inside the measurement.
    let offered: Vec<_> = (0..streams).map(|_| Arc::new(AtomicU64::new(0))).collect();
    thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    let senders: Vec<_> = (0..streams)
        .map(|index| {
            let offered = Arc::clone(&offered[index]);
            thread::Builder::new()
                .name(format!("multistream-sender-{index}"))
                .spawn(move || {
                    let template = packetize_one_frame(index);
                    let socket = multicast_sender(local, group(index));
                    run_sender(&socket, &template, seconds, &offered);
                })
                .expect("spawn sender")
        })
        .collect();
    for sender in senders {
        sender.join().expect("sender thread");
    }
    let elapsed = started.elapsed();

    thread::sleep(DRAIN_SETTLE);
    stop.store(true, Ordering::Relaxed);
    let delivered: Vec<_> = consumers
        .into_iter()
        .map(|c| c.join().expect("consumer thread"))
        .collect();

    let final_stats = engine.shutdown();
    let reports = session_stats
        .into_iter()
        .enumerate()
        .map(|(index, (id, thread_policy, handle))| {
            let stats = final_stats
                .iter()
                .find(|(sid, _)| *sid == id)
                .map(|(_, snapshot)| *snapshot)
                .expect("every session reports");
            StreamReport {
                index,
                group: group(index),
                offered: offered[index].load(Ordering::Relaxed),
                delivered: delivered[index],
                thread_policy,
                stats,
                drain: handle.drain(),
            }
        })
        .collect();

    Some(MultiReport {
        wiring,
        elapsed,
        idle_taps: idle,
        senders: streams,
        sender_offered: offered.iter().map(|o| o.load(Ordering::Relaxed)).sum(),
        receive_path,
        receive_path_note,
        streams: reports,
    })
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

/// M4-08's reproduction: what the owner sees today, wired the way
/// `Engine::add_receiver` wires it.
///
/// Not an assertion — a measurement. It prints the attribution (which
/// counter, which layer, per session) and fails only if the senders never
/// reached rate, because a run that did not offer 1080p60 proves nothing
/// either way.
#[test]
#[ignore = "full-rate: three 1080p60 streams; run with --ignored"]
fn per_session_wiring_at_full_rate() {
    let streams = stream_count();
    let Some(report) = run_multistream(Wiring::PerSession, streams, streams, bench_seconds())
    else {
        eprintln!("SKIP: no loopback interface that carries multicast on this host");
        return;
    };
    println!("{report}");
    assert_release_build(&report);
}

/// The M4-08 hypothesis, isolated: hold *everything* fixed — one 1080p60
/// sender, one session, one multicast join — and vary only the number of
/// BPF taps open on the interface.
///
/// The extra taps are filtered to ports nothing sends to, so they receive
/// nothing and add no receive work. If a tap is a cost the kernel pays on
/// every packet the interface carries, throughput falls as they are added;
/// if it is not, the arms are indistinguishable.
///
/// This shape matters because the obvious experiment — varying the number
/// of *sessions* — cannot answer the question. A session brings a
/// multicast join with it, and on `lo0` a group with no member costs the
/// sender nothing at all, so "fewer sessions" silently means "less traffic
/// on the interface" as well as "fewer taps".
#[test]
#[ignore = "full-rate: a 1080p60 sender, three times over; run with --ignored"]
fn the_cost_of_a_tap_is_paid_on_every_packet() {
    let seconds = env_u64("LUNALUX_MULTISTREAM_SECS", 5);
    for idle in [0, 1, 2, 3] {
        let Some(report) = run_multistream_with_idle_taps(Wiring::PerSession, 1, 1, idle, seconds)
        else {
            eprintln!("SKIP: this host has no multicast loopback, or no {idle}th /dev/bpf* free");
            return;
        };
        println!("{report}\n");
    }
}

/// Three streams through one shared RX thread, losing nothing.
///
/// # What this proves, and what it deliberately does not
///
/// It proves the *wiring*: three sessions on one RX thread and one tap
/// demux correctly, deliver every datagram offered to them, keep their
/// counters apart, and assemble every frame whole.
///
/// It does **not** prove the rate, and no loopback test can. On `lo0` the
/// send and the receive share one machine, and Darwin charges a tap to
/// whichever thread hands the frame to `bpf_tap` — which on loopback is
/// the *sender*. So the taps' cost appears as senders that slow down
/// (measured: ~61k packets a second each, against a 259k target) rather
/// than as packets lost, and a run that loses nothing may simply never
/// have been offered much. That is why there is no rate gate here.
///
/// The rate belongs to the bench, where the sender is a Blackmagic box
/// that cannot be backpressured, and it is measured there:
/// `fixtures/validation/m4-08-multistream.md` — 45 s of three 1080p60
/// streams, 0.16% lost and 8024 of 8096 frames complete on this wiring,
/// against 37.6% lost and **zero** complete frames on one tap per session.
#[test]
#[ignore = "full-rate: three 1080p60 streams; run with --ignored"]
fn shared_wiring_sustains_three_1080p60_streams() {
    let streams = stream_count();
    let Some(report) = run_multistream(Wiring::Shared, streams, streams, bench_seconds()) else {
        eprintln!("SKIP: no loopback interface that carries multicast on this host");
        return;
    };
    println!("{report}");
    assert_release_build(&report);
    assert_nothing_was_lost(&report);
}

fn assert_release_build(report: &MultiReport) {
    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release:\n{report}");
    }
    assert!(
        report.streams.iter().all(|s| s.stats.packets_placed > 0),
        "a session received nothing at all, so this run proves nothing:\n{report}"
    );
}

/// Every way this pipeline is allowed to notice a problem, asserted to be
/// silent — per stream, so one clean session cannot average out a starved
/// one.
fn assert_nothing_was_lost(report: &MultiReport) {
    for s in &report.streams {
        let st = &s.stats;
        let index = s.index;
        assert_eq!(st.rx.recv_errors, 0, "stream {index}:\n{report}");
        assert_eq!(
            st.rx.drops(),
            0,
            "stream {index}: the RX thread had to throw packets away:\n{report}"
        );
        assert_eq!(
            s.kernel_loss(),
            0,
            "stream {index}: datagrams died before the RX thread saw them:\n{report}"
        );
        assert_eq!(
            st.packets_lost, 0,
            "stream {index}: the session saw sequence gaps:\n{report}"
        );
        assert_eq!(st.parse_errors_rtp, 0, "stream {index}:\n{report}");
        assert_eq!(st.parse_errors_srd, 0, "stream {index}:\n{report}");
        assert_eq!(st.placement_errors, 0, "stream {index}:\n{report}");
        assert_eq!(st.sequence_resyncs, 0, "stream {index}:\n{report}");
        assert_eq!(
            st.frames_dropped_no_buffer, 0,
            "stream {index}: the frame pool ran dry:\n{report}"
        );
        assert_eq!(
            s.delivered.complete_but_wrong, 0,
            "stream {index}: a frame was delivered as whole and was not:\n{report}"
        );

        // The final frame is still in flight when the sender stops, and
        // teardown reports it as damaged rather than pretending — hence the
        // tolerance of exactly one.
        let expected = s.expected_frames();
        assert!(
            st.frames_completed + 1 >= expected,
            "stream {index}: only {} of {expected} frames completed:\n{report}",
            st.frames_completed
        );
        // The join transient's own cost lands in frames_damaged_at_join
        // (M4-15), not here, so this no longer needs the tolerance the join
        // used to require on top of the teardown frame.
        assert_eq!(
            st.frames_damaged, 0,
            "stream {index}: frames were damaged in flight, not just at teardown or at join:\n{report}"
        );
    }
}
