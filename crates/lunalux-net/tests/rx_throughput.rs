//! Full-rate RX throughput over loopback — the M2-06 Stage 0 harness.
//!
//! M2-HW-01 measured 71.9% sustained loss on a real 1080p60 stream, all of
//! it in the kernel socket buffer (`netstat -s -p udp` "dropped due to full
//! socket buffers"), with every app-level counter clean. That means the RX
//! thread was not taking datagrams off the socket fast enough — a property
//! of *this crate*, reproducible without a Blackmagic box on the desk.
//!
//! This harness reproduces it: a paced sender blasts 1080p60-shaped
//! datagrams at a real [`spawn_rx`] over loopback while a real consumer
//! drains the queue, and every datagram is accounted for at three points —
//! offered by the sender, taken off the socket by the RX thread, and
//! delivered to the consumer.
//!
//! # What counts as loss
//!
//! `lunalux-net`'s goal doc draws the line: socket-buffer overruns are
//! ours, wire drops are not. Over loopback there is no wire, so *every*
//! missing datagram is ours, split into two kinds:
//!
//! - **Kernel loss** (`offered - received`): the datagram reached the
//!   socket buffer and was overwritten before the RX thread read it.
//!   Invisible to our counters; only the sender's own count reveals it.
//!   This is the M2-HW-01 pathology.
//! - **App loss** ([`RxStatsSnapshot::drops`]): the RX thread read the
//!   datagram and could not place it — pool empty, queue full, truncated.
//!   Already counted, per packet-model.md rule 3.
//!
//! # Running it
//!
//! The acceptance run is `#[ignore]`d because it takes a minute and pegs
//! two cores:
//!
//! ```text
//! cargo test --release -p lunalux-net --test rx_throughput -- --ignored --nocapture
//! ```
//!
//! **Always in `--release`.** The report prints the build profile because
//! the M2-HW-01 artifacts never recorded theirs, and a debug build of the
//! RX loop is a different machine entirely. Knobs, all optional:
//! `LUNALUX_RX_BENCH_SECS`, `_PPS`, `_BYTES`, `_BURST`, `_POOL`, `_QUEUE`,
//! `_RCVBUF`.
//!
//! # What M4-10 added
//!
//! Three figures the report could not previously give, all of them things
//! the brief asked to be measured rather than assumed:
//!
//! - **syscalls per packet**, from `RxReceiver::loop_snapshot` — the
//!   number that showed the BPF path was making one `read` per packet;
//! - **RX-thread duty cycle**, from the same snapshot, split into working,
//!   waiting for packets, and neither (descheduled);
//! - **end-to-end latency**, `send()` to the consumer's `try_recv()`, from
//!   a monotonic stamp the sender writes into each datagram. That is a
//!   true wire-to-application figure and it is why it lives here rather
//!   than being inferred: `RxPacket::rx_time` is stamped when the batch is
//!   *read*, so a latency measured from it cannot see the time a packet
//!   spent waiting in the kernel buffer, which is exactly the cost
//!   batching trades for.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_with, BufferPool, InterfaceSelector, NetError, ReceivePath,
    ReceivePathPreference, RxConfig, RxLoopSnapshot, RxSocket, RxSocketConfig, RxStatsSnapshot,
    ThreadReservation, DEFAULT_RECV_BUFFER_BYTES,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};

// ---------------------------------------------------------------------
// The stream shape we are reproducing
// ---------------------------------------------------------------------

/// Packets per second in an uncompressed 1080p60 ST 2110-20 flow, the rate
/// M2-HW-01 failed at: 1920x1080 4:2:2 10-bit is 5,184,000 bytes per frame,
/// carried 1200 pixel-bytes at a time (4 packets per 4800-byte row, 1080
/// rows = 4320 packets per frame) at 60 frames per second.
const PPS_1080P60: u64 = 4320 * 60;

/// Datagram size that rate implies: a 12-byte RTP fixed header plus a
/// 1208-byte 2110-20 payload (2-byte extended sequence number + 6-byte SRD
/// header + 1200 pixel bytes). Matches the ~1220 B the M2-HW-01 evidence
/// observed on the wire.
const DATAGRAM_BYTES: usize = 1220;

/// Datagrams the sender emits back-to-back before re-checking the clock.
///
/// A real 2110 sender bursts too (ADR 0008) — a 1080p60 sender emits 4320
/// packets per 16.67 ms frame — and pacing every single packet would make
/// the *sender* the thing under test. 128 puts the burst period at ~494 µs
/// at 1080p60 rate, long enough that [`pace_until`] sleeps most of it
/// instead of spinning.
const SEND_BURST: u64 = 128;

/// Long enough that a startup transient cannot dominate, and the duration
/// the acceptance criterion names.
const ACCEPTANCE_SECS: u64 = 60;

/// Pool and queue big enough that neither is the binding constraint: 8192
/// buffers is ~32 ms of this flow, which is what `lunalux-stream`'s
/// defaults hand a real session.
const POOL_BUFFERS: usize = 8192;
const QUEUE_CAPACITY: usize = 8192;

/// How long the consumer keeps draining after the sender stops, so
/// in-flight datagrams are counted where they belong rather than as loss.
const DRAIN_SETTLE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------

/// The loopback interface, which a BPF tap has to be bound to by name.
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

/// One packet in every this many carries a latency sample.
///
/// A 45 s run at 1080p60 is 11.6 M packets; keeping every sample would
/// cost ~93 MB and make the harness the thing under measurement. One in 64
/// is still ~180 000 samples, far more than a p99 needs, and the sender
/// picks them by sequence number so both modes sample the same packets.
const LATENCY_SAMPLE_EVERY: u64 = 64;

/// A monotonic origin every thread in this process shares.
///
/// `Instant` cannot be put in a datagram, so the sender writes
/// nanoseconds-since-this and the consumer subtracts against the same
/// origin. Same process, same clock, so the difference is a real one-way
/// latency and not a clock comparison.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Percentiles of a latency sample set, in nanoseconds.
///
/// Sorted exactly rather than bucketed: this is a test harness with the
/// whole sample set in hand and no reason to approximate. Reported as the
/// sample at the percentile's index, so a p99 of 900 µs means 99% of
/// sampled packets arrived at the consumer within 900 µs of `send`.
#[derive(Debug, Clone, Copy, Default)]
struct LatencySummary {
    samples: u64,
    p50_ns: u64,
    p99_ns: u64,
    max_ns: u64,
}

/// The measurement window, as the consumer thread sees it.
///
/// The RX thread is started early — so it is inside `poll` before the
/// first datagram lands — and drained for [`DRAIN_SETTLE`] after the
/// sender stops, so in-flight datagrams are counted where they belong.
/// Both are right for a loss measurement and wrong for a duty cycle: loop
/// counters taken over the thread's whole life, divided by the sender's
/// elapsed time, report over 100% of a core spent waiting. So the harness
/// marks the two edges of the run and the consumer snapshots at each.
#[derive(Debug, Default)]
struct Window {
    open: AtomicBool,
    closed: AtomicBool,
}

/// What the RX thread did between those two marks.
fn loop_delta(after: RxLoopSnapshot, before: RxLoopSnapshot) -> RxLoopSnapshot {
    RxLoopSnapshot {
        passes: after.passes - before.passes,
        busy_ns: after.busy_ns - before.busy_ns,
        waits: after.waits - before.waits,
        wait_ns: after.wait_ns - before.wait_ns,
        reads: after.reads - before.reads,
        packets_read: after.packets_read - before.packets_read,
        // Maxima cannot be differenced. Keeping the run's own is honest
        // here: before the window opens the tap has seen no traffic, so
        // there is nothing earlier for either high-water mark to be from.
        batch_max: after.batch_max,
        batch_age_ns_max: after.batch_age_ns_max,
        batch_age_ns_total: after.batch_age_ns_total - before.batch_age_ns_total,
        batch_ages: after.batch_ages - before.batch_ages,
        cpu_user_ns: after.cpu_user_ns - before.cpu_user_ns,
        cpu_system_ns: after.cpu_system_ns - before.cpu_system_ns,
    }
}

impl LatencySummary {
    fn of(mut samples: Vec<u64>) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        samples.sort_unstable();
        let at = |q: f64| samples[(((samples.len() - 1) as f64) * q) as usize];
        Some(Self {
            samples: samples.len() as u64,
            p50_ns: at(0.50),
            p99_ns: at(0.99),
            max_ns: *samples.last().expect("non-empty"),
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct BenchParams {
    seconds: u64,
    target_pps: u64,
    datagram_bytes: usize,
    send_burst: u64,
    pool_buffers: usize,
    queue_capacity: usize,
    recv_buffer_bytes: usize,
    senders: usize,
    /// Which receive backend this run is measuring. Named, never
    /// inferred: a throughput figure whose backend was left to chance
    /// cannot be compared with any other.
    path: ReceivePathPreference,
    /// `BIOCIMMEDIATE` on the BPF path: one wakeup per frame instead of
    /// per batch. Named for the same reason `path` is — M4-10's whole
    /// result is the difference between these two runs.
    bpf_immediate: bool,
}

impl BenchParams {
    /// The acceptance shape: a full-rate 1080p60 flow for a full minute.
    fn acceptance() -> Self {
        Self {
            seconds: ACCEPTANCE_SECS,
            target_pps: PPS_1080P60,
            datagram_bytes: DATAGRAM_BYTES,
            send_burst: SEND_BURST,
            pool_buffers: POOL_BUFFERS,
            queue_capacity: QUEUE_CAPACITY,
            recv_buffer_bytes: DEFAULT_RECV_BUFFER_BYTES,
            senders: 1,
            path: ReceivePathPreference::Socket,
            bpf_immediate: false,
        }
    }

    /// The same shape, measured over the BPF backend (ADR 0012).
    fn over_bpf(mut self) -> Self {
        self.path = ReceivePathPreference::Bpf;
        self
    }

    /// The same shape again, over BPF with the pre-M4-10 read mode: wake
    /// on every frame. The "before" column of the batching measurement.
    fn with_immediate_reads(mut self) -> Self {
        self.bpf_immediate = true;
        self
    }

    /// Apply the `LUNALUX_RX_BENCH_*` overrides, so one build can sweep a
    /// parameter without a recompile. Anything unparseable is ignored
    /// loudly rather than silently defaulted — a typo'd sweep that quietly
    /// measures the default is worse than no sweep.
    fn with_env_overrides(mut self) -> Self {
        env_override("SECS", &mut self.seconds);
        env_override("PPS", &mut self.target_pps);
        env_override("BYTES", &mut self.datagram_bytes);
        env_override("BURST", &mut self.send_burst);
        env_override("POOL", &mut self.pool_buffers);
        env_override("QUEUE", &mut self.queue_capacity);
        env_override("RCVBUF", &mut self.recv_buffer_bytes);
        env_override("SENDERS", &mut self.senders);
        self
    }

    /// Datagrams one sender thread emits over the whole run. Above roughly
    /// half a million packets per second a single thread is spending all
    /// its time in `send`, so raising `senders` is the only way to offer a
    /// rate high enough to find the *receiver's* ceiling rather than the
    /// harness's.
    fn packets_per_sender(&self) -> u64 {
        (self.target_pps / self.senders as u64) * self.seconds
    }
}

fn env_override<T: std::str::FromStr>(key: &str, slot: &mut T) {
    let name = format!("LUNALUX_RX_BENCH_{key}");
    let Ok(raw) = std::env::var(&name) else {
        return;
    };
    match raw.parse() {
        Ok(value) => *slot = value,
        Err(_) => eprintln!("{name}: cannot parse {raw:?}, keeping the default"),
    }
}

/// Which build this ran in. The single most important line of the report:
/// the M2-HW-01 artifacts never recorded it, so "was the failing run a
/// debug build?" could not be answered from the evidence.
fn build_profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug (WARNING: not a valid throughput measurement)"
    } else {
        "release"
    }
}

// ---------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct BenchReport {
    params: BenchParams,
    elapsed: Duration,
    offered: u64,
    delivered_to_consumer: u64,
    rx: RxStatsSnapshot,
    granted_recv_buffer: usize,
    kernel_sockbuf_drops: Option<u64>,
    thread_policy: Option<ThreadReservation>,
    receive_path: ReceivePath,
    rx_loop: RxLoopSnapshot,
    latency: Option<LatencySummary>,
}

impl BenchReport {
    /// Datagrams the sender put on the socket that the RX thread never saw:
    /// they died in the kernel receive buffer. Saturating because the
    /// counters are sampled from two threads and can disagree by a packet.
    fn kernel_loss(&self) -> u64 {
        self.offered.saturating_sub(self.rx.received())
    }

    /// Every datagram that did not reach the consumer, wherever it died.
    /// Over loopback there is no wire, so all of it is attributable to us.
    fn total_loss(&self) -> u64 {
        self.offered.saturating_sub(self.delivered_to_consumer)
    }

    fn loss_ratio(&self) -> f64 {
        if self.offered == 0 {
            return 0.0;
        }
        self.total_loss() as f64 / self.offered as f64
    }

    fn offered_pps(&self) -> f64 {
        self.offered as f64 / self.elapsed.as_secs_f64()
    }

    fn achieved_pps(&self) -> f64 {
        self.rx.received() as f64 / self.elapsed.as_secs_f64()
    }
}

impl fmt::Display for BenchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "--- lunalux-net RX throughput (loopback) ---")?;
        writeln!(f, "build profile:      {}", build_profile())?;
        writeln!(f, "receive path:       {}", self.receive_path)?;
        writeln!(
            f,
            "shape:              {} B datagrams, target {} pkt/s for {} s \
             (burst {}, {} sender thread(s))",
            self.params.datagram_bytes,
            self.params.target_pps,
            self.params.seconds,
            self.params.send_burst,
            self.params.senders
        )?;
        writeln!(
            f,
            "pool / queue:       {} buffers / {} slots",
            self.params.pool_buffers, self.params.queue_capacity
        )?;
        writeln!(
            f,
            "SO_RCVBUF:          requested {}, granted {}",
            self.params.recv_buffer_bytes, self.granted_recv_buffer
        )?;
        match self.thread_policy {
            Some(p) => writeln!(
                f,
                "RX thread:          real-time reservation in force \
                 (period {} µs, computation {} µs, constraint {} µs)",
                p.period_ns / 1000,
                p.computation_ns / 1000,
                p.constraint_ns / 1000
            )?,
            None => writeln!(f, "RX thread:          default priority (no reservation)")?,
        }
        writeln!(f, "elapsed:            {:.2} s", self.elapsed.as_secs_f64())?;
        writeln!(
            f,
            "offered:            {} pkt ({:.0} pkt/s, {:.2} Gb/s)",
            self.offered,
            self.offered_pps(),
            self.offered_pps() * (self.params.datagram_bytes + 28) as f64 * 8.0 / 1e9
        )?;
        writeln!(
            f,
            "off the socket:     {} pkt ({:.0} pkt/s)",
            self.rx.received(),
            self.achieved_pps()
        )?;
        writeln!(f, "delivered:          {} pkt", self.delivered_to_consumer)?;
        writeln!(
            f,
            "kernel loss:        {} pkt   <- socket buffer overran before we read it",
            self.kernel_loss()
        )?;
        writeln!(
            f,
            "app loss:           {} pkt   (pool {}, queue {}, truncated {}, checksum {})",
            self.rx.drops(),
            self.rx.drops_pool_exhausted,
            self.rx.drops_queue_full,
            self.rx.truncated,
            self.rx.drops_bad_checksum
        )?;
        if self.receive_path.is_link_layer() {
            writeln!(
                f,
                "BPF kernel drops:   {} frame   <- the tap's own buffer overran (BIOCGSTATS)",
                self.rx.drops_bpf_kernel
            )?;
            writeln!(
                f,
                "not our flow:       {} frame",
                self.rx.packets_ignored_flow
            )?;
        }
        writeln!(f, "recv errors:        {}", self.rx.recv_errors)?;
        writeln!(f, "rx_time fallbacks:  {}", self.rx.rx_time_fallbacks)?;
        let l = &self.rx_loop;
        writeln!(
            f,
            "syscalls:           {} poll + {} read = {} for {} pkt ({})",
            l.waits,
            l.reads,
            l.waits + l.reads,
            l.packets_read,
            match l.syscalls_per_packet() {
                Some(per) => format!("{per:.4} per packet"),
                None => "no packets".to_string(),
            }
        )?;
        writeln!(
            f,
            "read batch:         {} mean, {} largest",
            match l.mean_batch() {
                Some(mean) => format!("{mean:.1}"),
                None => "-".to_string(),
            },
            l.batch_max
        )?;
        writeln!(
            f,
            "RX thread time:     {:.1}% working, {:.1}% waiting for packets, {:.1}% off CPU",
            l.duty_cycle(self.elapsed).unwrap_or(0.0) * 100.0,
            l.wait_ns as f64 / self.elapsed.as_nanos() as f64 * 100.0,
            l.off_cpu_ns(self.elapsed) as f64 / self.elapsed.as_nanos() as f64 * 100.0
        )?;
        writeln!(
            f,
            "RX thread CPU:      {:.1}% of a core ({:.0}% system)   <- what a reservation \
             must be sized from",
            l.cpu_duty_cycle(self.elapsed).unwrap_or(0.0) * 100.0,
            l.system_share().unwrap_or(0.0) * 100.0
        )?;
        if l.batch_ages > 0 {
            writeln!(
                f,
                "batch age:          {} µs mean, {} µs worst   <- how long the oldest \
                 packet in a read had waited",
                l.mean_batch_age_ns().unwrap_or(0) / 1000,
                l.batch_age_ns_max / 1000
            )?;
        }
        match self.latency {
            Some(lat) => writeln!(
                f,
                "latency send→app:   p50 {} µs, p99 {} µs, max {} µs ({} samples)",
                lat.p50_ns / 1000,
                lat.p99_ns / 1000,
                lat.max_ns / 1000,
                lat.samples
            )?,
            None => writeln!(f, "latency send→app:   no samples")?,
        }
        if let Some(drops) = self.kernel_sockbuf_drops {
            writeln!(
                f,
                "netstat delta:      {drops} \"dropped due to full socket buffers\""
            )?;
        }
        write!(
            f,
            "LOSS:               {:.3}% of offered",
            self.loss_ratio() * 100.0
        )
    }
}

// ---------------------------------------------------------------------
// The kernel's own opinion
// ---------------------------------------------------------------------

/// `netstat -s -p udp`'s "dropped due to full socket buffers" counter — the
/// exact number M2-HW-01 bracketed its headline run with, so the loopback
/// harness and the live evidence can be read in the same units.
///
/// Host-wide, so it also counts anything else on the machine; over a short
/// bracketed run with an otherwise idle host it is dominated by us. `None`
/// where the counter cannot be read (Linux spells it differently).
fn udp_sockbuf_drops() -> Option<u64> {
    let output = std::process::Command::new("netstat")
        .args(["-s", "-p", "udp"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find(|line| line.contains("dropped due to full socket buffers"))?;
    line.split_whitespace().next()?.parse().ok()
}

// ---------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------

/// Wait until `target` has elapsed since `start`, sleeping the bulk of it
/// and spinning the last stretch.
///
/// macOS `thread::sleep` overshoots by hundreds of microseconds under load
/// (research/01 finding 2: per-packet *waking* is impossible), which at a
/// 123 µs burst period would make the sender the bottleneck instead of the
/// receiver. Spinning the tail is exactly the honest spin-hybrid ADR 0008
/// specifies for the real sender.
fn pace_until(start: Instant, target: Duration) {
    /// How much of the wait to spin rather than sleep. Kept small on
    /// purpose: at three concurrent flows a 300 µs spin tail cost each
    /// sender most of a core and starved the very receivers under test.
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

/// Blast `params.total_packets()` datagrams at `target`, paced to
/// `params.target_pps`, and report how many actually went out.
///
/// The payload is a fixed template with a sequence number written into the
/// first 8 bytes — the RX loop never looks at datagram contents (this crate
/// knows nothing about RTP), so shape beyond size and rate cannot change
/// what is being measured. The equivalent harness that *does* care about
/// contents, driving real packetization and reassembly, is
/// `lunalux-stream/tests/rx_throughput_session.rs`.
fn run_sender(target: SocketAddrV4, params: BenchParams, offered: &AtomicU64) {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    socket.connect(target).expect("connect sender");

    let mut payload = vec![0xa5u8; params.datagram_bytes];
    let pps = params.target_pps / params.senders as u64;
    let nanos_per_packet = 1_000_000_000.0 / pps as f64;
    let total = params.packets_per_sender();

    let start = Instant::now();
    let mut sent: u64 = 0;
    while sent < total {
        pace_until(
            start,
            Duration::from_nanos((sent as f64 * nanos_per_packet) as u64),
        );
        let burst = params.send_burst.min(total - sent);
        for _ in 0..burst {
            payload[..8].copy_from_slice(&sent.to_be_bytes());
            // Sampled packets carry the moment they were handed to the
            // kernel; everything else carries zero, which the consumer
            // reads as "not a sample". Stamped inside the burst loop, as
            // late as it can be, so the pacing wait is not counted as
            // latency.
            let stamp = if sent.is_multiple_of(LATENCY_SAMPLE_EVERY) {
                epoch().elapsed().as_nanos() as u64
            } else {
                0
            };
            payload[8..16].copy_from_slice(&stamp.to_be_bytes());
            // A loopback send can fail with ENOBUFS when the receive side
            // is badly behind. That is the kernel telling us the same
            // thing the drop counters do; skip the datagram and keep the
            // pacing honest rather than counting it as offered.
            if socket.send(&payload).is_ok() {
                offered.fetch_add(1, Ordering::Relaxed);
            }
            sent += 1;
        }
    }
}

/// The send stamp a sampled datagram carries, or `None` for the ones that
/// carry none. Zero is the "not sampled" marker, so a packet that really
/// did take zero nanoseconds — which no packet does — would be skipped.
fn stamp_of(data: &[u8]) -> Option<u64> {
    let raw = u64::from_be_bytes(data.get(8..16)?.try_into().ok()?);
    (raw != 0).then_some(raw)
}

/// One receive flow under test: its own socket, RX thread and consumer —
/// the shape `lunalux-stream` gives each session, and the shape M2-HW-01
/// ran three of (as three `probe live` processes).
struct Flow {
    addr: SocketAddrV4,
    granted_recv_buffer: usize,
    thread_policy: Option<ThreadReservation>,
    receive_path: ReceivePath,
    stop: Arc<AtomicBool>,
    consumer: thread::JoinHandle<ConsumerResult>,
    window: Arc<Window>,
}

/// Everything the consumer thread knows when it stops.
struct ConsumerResult {
    delivered: u64,
    rx: RxStatsSnapshot,
    rx_loop: RxLoopSnapshot,
    latency_ns: Vec<u64>,
}

/// Bind, start the RX thread, and start a consumer draining it.
///
/// `None` when the run asked for a backend this host cannot provide — the
/// BPF path on a machine without the `access_bpf` grant. Skipping is the
/// only honest answer there: falling back would report a socket-path
/// number under a BPF heading.
fn start_flow(params: BenchParams) -> Option<Flow> {
    // A BPF tap must be bound to a named interface; the socket path does
    // not care, and naming one changes nothing about what it measures.
    let socket = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_recv_buffer_bytes(params.recv_buffer_bytes)
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind loopback receive socket");
    let addr = socket.local_addr();
    let granted_recv_buffer = socket.recv_buffer_bytes();

    let pool = BufferPool::new(params.pool_buffers, params.datagram_bytes).expect("pool");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let rx = match spawn_rx_with(
        vec![socket],
        pool,
        timebase,
        &RxConfig::new(params.queue_capacity)
            .with_path(params.path)
            .with_bpf_immediate(params.bpf_immediate),
    ) {
        Ok(rx) => rx,
        Err(NetError::BpfUnavailable { reason }) => {
            eprintln!(
                "SKIP: this host cannot open a BPF device ({reason}). On macOS run \
                 lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
            );
            return None;
        }
        Err(other) => panic!("spawn rx: {other}"),
    };
    let thread_policy = rx.thread_policy();
    let receive_path = rx.receive_path();

    // The consumer: a real one, on its own thread, doing the cheapest
    // possible thing with a packet so that anything the report blames on
    // us is the RX path's own cost and not the consumer's.
    let stop = Arc::new(AtomicBool::new(false));
    let consumer_stop = Arc::clone(&stop);
    let window = Arc::new(Window::default());
    let consumer_window = Arc::clone(&window);
    let consumer = thread::spawn(move || {
        // Spin briefly on an empty queue, then yield. A pure spin costs a
        // whole core per flow, which on an 8-core machine makes the
        // multi-flow measurement a study of the harness rather than of the
        // receiver; yielding keeps the consumer responsive without
        // pretending it needs a core to itself.
        const SPINS_BEFORE_YIELD: u32 = 256;
        let mut delivered: u64 = 0;
        let mut idle_spins: u32 = 0;
        // Sized up front so a `push` on the hot side never allocates
        // mid-run and turns an allocator stall into a latency sample.
        let mut latency_ns: Vec<u64> = Vec::with_capacity(
            (params.target_pps * params.seconds / LATENCY_SAMPLE_EVERY) as usize + 1024,
        );
        let mut at_open: Option<RxLoopSnapshot> = None;
        let mut at_close: Option<RxLoopSnapshot> = None;
        while !consumer_stop.load(Ordering::Relaxed) {
            // Two cheap atomic loads per pass of a loop that already
            // spins; the snapshots themselves are taken once each.
            if at_open.is_none() && consumer_window.open.load(Ordering::Relaxed) {
                at_open = Some(rx.loop_snapshot());
            }
            if at_close.is_none() && consumer_window.closed.load(Ordering::Relaxed) {
                at_close = Some(rx.loop_snapshot());
            }
            let mut idle = true;
            while let Some(packet) = rx.try_recv() {
                delivered += 1;
                idle = false;
                if let Some(sent_ns) = stamp_of(&packet.data) {
                    let now_ns = epoch().elapsed().as_nanos() as u64;
                    latency_ns.push(now_ns.saturating_sub(sent_ns));
                }
                drop(packet); // buffer straight back to the pool
            }
            if idle {
                idle_spins += 1;
                if idle_spins >= SPINS_BEFORE_YIELD {
                    idle_spins = 0;
                    thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            } else {
                idle_spins = 0;
            }
        }
        let rx_loop = loop_delta(
            at_close.unwrap_or_else(|| rx.loop_snapshot()),
            at_open.unwrap_or_default(),
        );
        ConsumerResult {
            delivered,
            rx: rx.shutdown(),
            rx_loop,
            latency_ns,
        }
    });

    Some(Flow {
        addr,
        granted_recv_buffer,
        thread_policy,
        receive_path,
        stop,
        consumer,
        window,
    })
}

impl Flow {
    /// Stop the consumer and fold everything measured into a report.
    fn finish(self, params: BenchParams, elapsed: Duration, offered: u64) -> BenchReport {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.consumer.join().expect("consumer thread");
        BenchReport {
            params,
            elapsed,
            offered,
            delivered_to_consumer: result.delivered,
            rx: result.rx,
            granted_recv_buffer: self.granted_recv_buffer,
            kernel_sockbuf_drops: None,
            thread_policy: self.thread_policy,
            receive_path: self.receive_path,
            rx_loop: result.rx_loop,
            latency: LatencySummary::of(result.latency_ns),
        }
    }
}

/// Run one measurement and return everything that can be said about it.
/// `None` when this host cannot provide the backend the run asked for.
fn run_bench(params: BenchParams) -> Option<BenchReport> {
    let flow = start_flow(params)?;
    let addr = flow.addr;

    // Let the RX thread reach `poll` before the first datagram lands, so
    // startup is not measured as loss.
    thread::sleep(Duration::from_millis(50));

    let offered = Arc::new(AtomicU64::new(0));
    let before = udp_sockbuf_drops();
    let started = Instant::now();
    flow.window.open.store(true, Ordering::Relaxed);
    let senders: Vec<_> = (0..params.senders)
        .map(|_| {
            let offered = Arc::clone(&offered);
            thread::spawn(move || run_sender(addr, params, &offered))
        })
        .collect();
    for sender in senders {
        sender.join().expect("sender thread");
    }
    let elapsed = started.elapsed();
    flow.window.closed.store(true, Ordering::Relaxed);

    thread::sleep(DRAIN_SETTLE);
    let after = udp_sockbuf_drops();

    let mut report = flow.finish(params, elapsed, offered.load(Ordering::Relaxed));
    report.kernel_sockbuf_drops = before.zip(after).map(|(a, b)| b.saturating_sub(a));
    Some(report)
}

/// Run `flows` independent receive flows at once, each with its own socket,
/// RX thread, consumer and sender.
///
/// This is the M2-HW-01 three-stream shape without the hardware: three
/// separate `probe live` processes each ran exactly this. What that session
/// could not explain was the *shape* of the degradation — per-process CPU
/// fell to ~20% while per-stream loss got worse (86.9%, against 71.9% for
/// one stream alone), which does not look like any one receiver being the
/// bottleneck.
fn run_multi_flow_bench(params: BenchParams, flows: usize) -> Vec<BenchReport> {
    let started_flows: Vec<Flow> = (0..flows)
        .map(|_| start_flow(params).expect("the socket path is always available"))
        .collect();
    thread::sleep(Duration::from_millis(50));

    let offered: Vec<Arc<AtomicU64>> = (0..flows).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let started = Instant::now();
    for flow in &started_flows {
        flow.window.open.store(true, Ordering::Relaxed);
    }
    let senders: Vec<_> = started_flows
        .iter()
        .zip(offered.iter())
        .map(|(flow, offered)| {
            let addr = flow.addr;
            let offered = Arc::clone(offered);
            thread::spawn(move || run_sender(addr, params, &offered))
        })
        .collect();
    for sender in senders {
        sender.join().expect("sender thread");
    }
    let elapsed = started.elapsed();
    for flow in &started_flows {
        flow.window.closed.store(true, Ordering::Relaxed);
    }
    thread::sleep(DRAIN_SETTLE);

    started_flows
        .into_iter()
        .zip(offered.iter())
        .map(|(flow, offered)| flow.finish(params, elapsed, offered.load(Ordering::Relaxed)))
        .collect()
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

/// Serializes every test in this file that puts a flow on loopback.
///
/// `cargo test` runs tests in parallel by default, and two full-rate
/// harnesses on one machine do not measure throughput — they measure each
/// other. Left unguarded, `--ignored` with no name filter runs both of the
/// tests below at once and the single-flow one reports ~77% loss, which is
/// a spectacularly misleading way to fail: it looks exactly like the
/// M2-HW-01 pathology this task exists to fix. Taking this lock is what
/// makes the documented command in the module docs correct as written,
/// rather than correct only if the reader also knows to pass
/// `--test-threads=1`.
///
/// The gentle tests take it too (M4-10). They are cheap individually, but
/// each one is a sender at 20 000 pkt/s plus — on the BPF arms — a tap on
/// `lo0`, and Darwin charges a loopback tap to the *thread that sends*
/// (M4-08). Two at once therefore slow every other loopback sender on the
/// machine, including other test binaries', for no benefit to either.
static FULL_RATE: Mutex<()> = Mutex::new(());

/// Poisoning is irrelevant here — the lock guards a machine, not data — so
/// a panicking test must not wedge every test after it.
fn full_rate_guard() -> MutexGuard<'static, ()> {
    FULL_RATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The M2-06 acceptance criterion: a full-rate 1080p60 flow, sustained for
/// a minute, with no loss attributable to us.
///
/// `#[ignore]`d — it runs for a minute and saturates two cores, which is
/// not something `cargo test` should do by default. Run it explicitly:
///
/// ```text
/// cargo test --release -p lunalux-net --test rx_throughput -- --ignored --nocapture
/// ```
#[test]
#[ignore = "full-rate: takes ACCEPTANCE_SECS and saturates two cores; run with --ignored"]
fn sustains_1080p60_over_loopback_without_loss() {
    let _serialized = full_rate_guard();
    let params = BenchParams::acceptance().with_env_overrides();
    let report = run_bench(params).expect("the socket path is always available");
    println!("{report}");

    // Not `assert!(!cfg!(debug_assertions))`: that is a constant, and the
    // point is to fail the *run*, loudly, with the report attached.
    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release:\n{report}");
    }
    // The sender has to have actually offered the rate, or a clean loss
    // number means only that we were never pushed.
    assert!(
        report.offered_pps() >= params.target_pps as f64 * 0.98,
        "the sender never reached the target rate ({:.0} of {} pkt/s), so this run proves \
         nothing about the receiver:\n{report}",
        report.offered_pps(),
        params.target_pps
    );
    assert_eq!(report.rx.recv_errors, 0, "recv errors:\n{report}");
    assert_eq!(
        report.rx.drops(),
        0,
        "datagrams reached the RX thread and were dropped:\n{report}"
    );
    assert_eq!(
        report.kernel_loss(),
        0,
        "datagrams died in the kernel socket buffer — the M2-HW-01 pathology:\n{report}"
    );
    assert_eq!(report.total_loss(), 0, "loss:\n{report}");
}

/// Keeps the harness itself compiling and working in ordinary `cargo test`
/// runs: a short, low-rate run that asserts only plumbing (datagrams are
/// offered, taken off the socket and delivered, with no receive errors).
///
/// Deliberately asserts nothing about loss: this runs in debug builds on
/// loaded CI runners, where dropping a loopback datagram is the kernel's
/// prerogative and not a regression in anything.
#[test]
fn the_harness_accounts_for_every_datagram_at_a_gentle_rate() {
    let _serialized = full_rate_guard();
    let params = BenchParams {
        seconds: 1,
        target_pps: 20_000,
        ..BenchParams::acceptance()
    };
    let report = run_bench(params).expect("the socket path is always available");
    println!("{report}");

    assert!(report.offered > 0, "nothing was sent:\n{report}");
    assert_eq!(report.rx.recv_errors, 0, "{report}");
    assert!(
        report.delivered_to_consumer > 0,
        "nothing reached the consumer:\n{report}"
    );
    assert!(
        report.delivered_to_consumer <= report.offered,
        "more delivered than sent:\n{report}"
    );
    assert_eq!(
        report.rx.packets,
        report.rx.received() - report.rx.drops(),
        "counter arithmetic disagrees with itself:\n{report}"
    );
}

/// The M2-06 acceptance criterion again, over the BPF backend — the
/// M2-09 acceptance criterion.
///
/// Loopback cannot reproduce the *reason* BPF exists (the dispatch ceiling
/// research/04 measured is a property of a real NIC's input path, and
/// loopback does not have one), so a clean result here is not the M2 exit.
/// What it does prove, without hardware, is that the backend itself
/// sustains full 1080p60 rate: the filter, the chunk walk, the unwrap, the
/// demux and the copy into a pool buffer, at 259k pkt/s, with the tap's
/// own kernel drop counter read and asserted at zero.
///
/// ```text
/// cargo test --release -p lunalux-net --test rx_throughput -- --ignored --nocapture
/// ```
#[test]
#[ignore = "full-rate: takes ACCEPTANCE_SECS and saturates two cores; run with --ignored"]
fn sustains_1080p60_over_loopback_bpf_without_loss() {
    let _serialized = full_rate_guard();
    let params = BenchParams::acceptance().over_bpf().with_env_overrides();
    let Some(report) = run_bench(params) else {
        return; // no BPF on this host; start_flow already said so
    };
    println!("{report}");

    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release:\n{report}");
    }
    assert_eq!(
        report.receive_path,
        ReceivePath::Bpf,
        "this run did not measure the BPF path:\n{report}"
    );
    assert!(
        report.offered_pps() >= params.target_pps as f64 * 0.98,
        "the sender never reached the target rate ({:.0} of {} pkt/s), so this run proves \
         nothing about the receiver:\n{report}",
        report.offered_pps(),
        params.target_pps
    );
    assert_eq!(report.rx.recv_errors, 0, "recv errors:\n{report}");
    assert_eq!(
        report.rx.drops(),
        0,
        "datagrams reached the RX thread and were dropped:\n{report}"
    );
    assert_eq!(
        report.rx.drops_bpf_kernel, 0,
        "the tap's kernel buffer overran — the reader did not keep up:\n{report}"
    );
    assert_eq!(
        report.rx.packets_ignored_flow, 0,
        "the filter and the parser disagree about what belongs to this flow:\n{report}"
    );
    assert_eq!(report.total_loss(), 0, "loss:\n{report}");
}

/// The BPF path's counterpart to
/// [`the_harness_accounts_for_every_datagram_at_a_gentle_rate`]: keeps the
/// backend exercised in ordinary `cargo test` runs, at a rate a loaded CI
/// runner can meet, asserting plumbing rather than loss.
#[test]
fn the_bpf_path_accounts_for_every_datagram_at_a_gentle_rate() {
    let _serialized = full_rate_guard();
    let params = BenchParams {
        seconds: 1,
        target_pps: 20_000,
        ..BenchParams::acceptance().over_bpf()
    };
    let Some(report) = run_bench(params) else {
        return;
    };
    println!("{report}");

    assert_eq!(report.receive_path, ReceivePath::Bpf);
    assert!(report.offered > 0, "nothing was sent:\n{report}");
    assert_eq!(report.rx.recv_errors, 0, "{report}");
    assert!(
        report.delivered_to_consumer > 0,
        "nothing reached the consumer:\n{report}"
    );
    assert!(
        report.delivered_to_consumer <= report.offered,
        "more delivered than sent:\n{report}"
    );
    assert_eq!(
        report.rx.packets,
        report.rx.received() - report.rx.drops(),
        "counter arithmetic disagrees with itself:\n{report}"
    );
    assert_eq!(
        report.rx.packets_ignored_flow, 0,
        "somebody else's traffic reached the demux:\n{report}"
    );
}

/// M4-10's acceptance, in the form `cargo test` can keep honest: with
/// batching on, one `read` takes many packets off the tap and the receive
/// path costs well under one syscall per packet.
///
/// Asserted only in the direction that cannot flake. A busy or debug-built
/// host makes the RX thread *later* to each read, so batches get bigger
/// and this bound gets easier; nothing about being loaded can make a
/// batched read return one packet. The reverse claim — that immediate mode
/// costs about one syscall per packet — is a measurement rather than an
/// invariant, and it lives in the `#[ignore]`d comparison below.
#[test]
fn batched_reads_take_many_packets_at_a_gentle_rate() {
    let _serialized = full_rate_guard();
    let params = BenchParams {
        seconds: 1,
        target_pps: 20_000,
        ..BenchParams::acceptance().over_bpf()
    };
    let Some(report) = run_bench(params) else {
        return;
    };
    println!("{report}");

    assert_eq!(report.receive_path, ReceivePath::Bpf);
    assert!(
        report.rx_loop.packets_read > 0,
        "nothing was read:\n{report}"
    );
    assert!(
        report.rx_loop.batch_max > 1,
        "no read ever returned more than one packet, so batching is not happening \
         at all:\n{report}"
    );
    let per_packet = report
        .rx_loop
        .syscalls_per_packet()
        .expect("packets were read");
    assert!(
        per_packet < 1.0,
        "the receive path is still paying about a syscall per packet ({per_packet:.3}), \
         which is the M4-10 finding rather than the M4-10 fix:\n{report}"
    );
    // The trade, bounded: nothing may wait longer than the read timeout
    // plus the time one batch takes to process. Generous here because a
    // debug build on a loaded CI runner processes a batch slowly; the
    // point is that it is bounded at all, not the exact bound.
    assert!(
        report.rx_loop.batch_age_ns_max < 100_000_000,
        "a packet waited more than 100 ms to be read, which is not a bounded \
         wait:\n{report}"
    );
}

/// The M4-10 measurement itself: the same full-rate flow received twice,
/// once with `BIOCIMMEDIATE` (the pre-M4-10 default) and once batched,
/// with everything else held fixed.
///
/// Prints a comparison rather than asserting a ratio. The acceptance
/// criterion is an order of magnitude fewer syscalls per packet, which
/// this does assert, but the duty cycle and the latency columns are
/// evidence for a SESSION-NOTES table and a machine-dependent one — a
/// threshold on them would be a threshold on the runner.
///
/// ```text
/// cargo test --release -p lunalux-net --test rx_throughput -- --ignored --nocapture \
///     batching_beats_immediate_reads
/// ```
#[test]
#[ignore = "full-rate: two ACCEPTANCE_SECS runs back to back; run with --ignored"]
fn batching_beats_immediate_reads() {
    let _serialized = full_rate_guard();
    let params = BenchParams::acceptance().over_bpf().with_env_overrides();

    let Some(immediate) = run_bench(params.with_immediate_reads()) else {
        return;
    };
    println!("--- BEFORE: BIOCIMMEDIATE, one wakeup per frame ---\n{immediate}\n");
    let batched = run_bench(params).expect("BPF was available a moment ago");
    println!("--- AFTER: batched reads ---\n{batched}\n");

    let before = immediate
        .rx_loop
        .syscalls_per_packet()
        .expect("packets were read");
    let after = batched
        .rx_loop
        .syscalls_per_packet()
        .expect("packets were read");
    println!(
        "syscalls per packet: {before:.4} -> {after:.4}  ({:.1}x fewer)",
        before / after
    );

    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release");
    }
    assert!(
        after * 10.0 < before,
        "batching did not buy an order of magnitude: {before:.4} -> {after:.4} \
         syscalls per packet"
    );
}

/// The M2-HW-01 three-stream shape: three independent 1080p60 flows at
/// once, each with its own socket, RX thread and consumer.
///
/// That session saw all three degrade to 86.9% loss — *worse* per stream
/// than one stream alone managed — while per-process CPU fell to ~20%, and
/// concluded a different, shared bottleneck was in play. This is the same
/// arrangement with the hardware taken out of it, which is the only part of
/// that question a loopback harness can answer: it exercises three
/// independent receivers competing for CPU and for one host network stack,
/// but *not* the NIC's multicast dispatch across three groups, which is the
/// other candidate and cannot be reproduced here.
///
/// ```text
/// cargo test --release -p lunalux-net --test rx_throughput -- --ignored --nocapture
/// ```
#[test]
#[ignore = "full-rate: three concurrent 1080p60 flows; run with --ignored"]
fn sustains_three_concurrent_1080p60_flows() {
    let _serialized = full_rate_guard();
    const FLOWS: usize = 3;
    let params = BenchParams::acceptance().with_env_overrides();
    let reports = run_multi_flow_bench(params, FLOWS);

    let mut offered = 0u64;
    let mut received = 0u64;
    for (index, report) in reports.iter().enumerate() {
        println!("--- flow {index} ---\n{report}\n");
        offered += report.offered;
        received += report.rx.received();
    }
    println!(
        "=== aggregate: {:.0} pkt/s offered, {:.0} pkt/s received across {FLOWS} flows ===",
        offered as f64 / reports[0].elapsed.as_secs_f64(),
        received as f64 / reports[0].elapsed.as_secs_f64(),
    );

    if cfg!(debug_assertions) {
        panic!("this measures nothing in a debug build — rerun with --release");
    }

    // App-level counters are meaningful whatever the offered rate turned
    // out to be: nothing the RX thread actually took off a socket may go
    // missing without a name, on any flow.
    for (index, report) in reports.iter().enumerate() {
        assert_eq!(report.rx.recv_errors, 0, "flow {index}:\n{report}");
        assert_eq!(report.rx.drops(), 0, "flow {index} app loss:\n{report}");
    }

    // Whether the *receiver* can be judged at all depends on whether this
    // machine could offer three full-rate flows in the first place.
    let short = reports
        .iter()
        .any(|r| r.offered_pps() < params.target_pps as f64 * 0.98);
    if short {
        let offered: f64 = reports.iter().map(|r| r.offered_pps()).sum();
        let received: f64 = reports.iter().map(|r| r.achieved_pps()).sum();
        eprintln!(
            "SKIP sustains_three_concurrent_1080p60_flows: this machine could only offer \
             {offered:.0} pkt/s aggregate ({:.0} per flow, against {} wanted). A loopback \
             harness has to generate its load on the machine under test, and this host's \
             loopback send path shares a ceiling near 610k pkt/s regardless of burst size — \
             so three full-rate flows cannot be *offered* here, let alone judged. What this \
             run does show: the receivers took {received:.0} pkt/s aggregate with every \
             app-level counter at zero. The three-stream question M2-HW-01 raised needs the \
             bench, where the load comes from the Blackmagic box and the Mac only receives — \
             see that brief's rerun instructions.",
            offered / reports.len() as f64,
            params.target_pps,
        );
        return;
    }

    for (index, report) in reports.iter().enumerate() {
        assert_eq!(
            report.total_loss(),
            0,
            "flow {index} lost datagrams — the M2-HW-01 three-stream shape:\n{report}"
        );
    }
}
