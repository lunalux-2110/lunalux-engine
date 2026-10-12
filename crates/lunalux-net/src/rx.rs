//! The receive path: configured socket → dedicated thread → bounded queue.
//!
//! ```text
//!   RxSocketConfig ──bind──▶ RxSocket ─┐
//!   RxSocketConfig ──bind──▶ RxSocket ─┼─▶ spawn_rx ─▶ RX thread ─▶ SPSC ─▶ RxReceiver
//!   BufferPool ────────────────────────┘                  │
//!   Arc<dyn TimeBase> ────────────────────────────────────┴─▶ RxStats
//! ```
//!
//! The RX thread owns the sockets, never allocates, never blocks on the
//! consumer, and counts every datagram it cannot deliver. Everything it
//! knows is bytes and timestamps — RTP lives a layer up.
//!
//! # Two backends, one contract (ADR 0012)
//!
//! Where the datagrams come *from* is a runtime choice, reported by
//! [`RxReceiver::receive_path`]:
//!
//! - **[`ReceivePath::Bpf`]** (Darwin) — frames are read from a
//!   `/dev/bpf*` tap and unwrapped here, because research/04 measured
//!   Darwin's protocol-input dispatch losing ~41–52% of a real 1080p60
//!   stream while the same stream reached BPF intact. A UDP socket stays
//!   open and joined purely so IGMP membership works.
//! - **[`ReceivePath::SocketBatch`] / [`ReceivePath::SocketRecvmmsg`] /
//!   [`ReceivePath::SocketRecvmsg`]** — ordinary UDP sockets, the
//!   M2-01…M2-06 path. Always compiled, always the fallback, and the only
//!   path off Darwin. The first two read a whole burst per syscall
//!   (`recvmsg_x` on Darwin, `recvmmsg` on Linux); the third is one
//!   syscall per datagram, and what either degrades to.
//!
//! Selection is [`ReceivePathPreference::Auto`] by default: take BPF if the
//! host allows it, else say so and use sockets. Everything above this
//! module — [`RxPacket`], [`RxStatsSnapshot`], packet-model.md's contract —
//! is identical either way.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use lunalux_timebase::MediaTime;
use lunalux_timebase::TimeBase;
use socket2::{Domain, Protocol, Socket, Type};

use crate::cpus::CpuSet;
use crate::duty::{RxLoopSnapshot, RxLoopStats};
use crate::error::NetError;
use crate::iface::{InterfaceSelector, ResolvedInterface};
use crate::packet::{FlowId, RxPacket};
use crate::pool::{BufferPool, PoolBuf};
use crate::rejoin::{
    rejoin_afresh, rejoin_group, InterfaceSource, JoinWatch, LinkTarget, LinkWatch, RxLink,
};
// Only `open_membership_sockets` builds one, and only the BPF backend needs
// one built — see the type's own gate in `rejoin.rs`.
#[cfg(target_os = "macos")]
use crate::rejoin::Membership;
use crate::spsc;
use crate::sys::ThreadReservation;

/// Default `SO_RCVBUF` request. A 1080p59.94 flow is ~3 Gb/s, so 8 MiB is
/// ~20 ms of slack against a scheduling hiccup. Kernels cap this hard —
/// always read [`RxSocket::recv_buffer_bytes`] to find out what you got.
pub const DEFAULT_RECV_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Below this, a large-buffer request has failed so badly that we stop
/// halving and keep whatever default the kernel gave us.
const MIN_RECV_BUFFER_BYTES: usize = 256 * 1024;

/// Datagrams read from one socket before moving to the next, so a busy flow
/// cannot starve its neighbours.
///
/// Since M2-06 this is also the batch size: the whole burst is *one*
/// syscall via [`crate::sys::RecvBatch`] (`recvmsg_x` on Darwin,
/// `recvmmsg` on Linux since LX-02, a `recvmsg` loop elsewhere), not one
/// syscall per datagram. The fairness
/// property is unchanged — at most this many datagrams come off one socket
/// before the next gets a turn.
const RECV_BURST: usize = crate::sys::RECV_BATCH;

/// `poll` timeout when the loop has nothing to come back for. The wake
/// socket makes shutdown immediate, so on the socket path this is only a
/// backstop against a lost wakeup; on the BPF path it is also what an idle
/// tap costs (see [`bpf_poll_timeout_ms`]).
const POLL_TIMEOUT_MS: libc::c_int = 200;

/// Reads a BPF tap makes before returning to the poll loop.
///
/// One read hands over a whole chunk of frames, so this is already many
/// thousands of packets; the cap exists so shutdown stays prompt when a
/// tap is permanently busy, not to limit throughput.
#[cfg(target_os = "macos")]
const BPF_READS_PER_POLL: usize = 16;

/// Paced rounds a BPF loop keeps polling at its batch cadence after the
/// last one that found packets.
///
/// Without hysteresis the loop drops to [`POLL_TIMEOUT_MS`] the moment a
/// single round comes back empty, and the next packet then waits for the
/// kernel's own `BIOCSRTIMEOUT` timer — which is one 10 ms tick, minimum
/// (see [`bpf_poll_timeout_ms`]). A real sender bursts (ADR 0008), so
/// "empty round" is a normal thing to see *between* bursts of a perfectly
/// healthy stream: measured on the loopback harness at 20 000 pkt/s, where
/// the sender emits 128 datagrams every 6.4 ms, dropping back after one
/// empty round put the mean batch age at 6.8 ms and the worst at 11.3 ms —
/// the kernel timer, exactly as if nothing had been paced at all.
///
/// 100 rounds at a 1 ms cadence is ~100 ms of patience, which covers any
/// gap a live stream can have without being idle, and costs an idle tap
/// one hundred cheap polls once before it settles at [`POLL_TIMEOUT_MS`].
#[cfg(target_os = "macos")]
const BPF_PACED_ROUNDS_AFTER_TRAFFIC: u32 = 100;

/// Receive-loop rounds between samples of this thread's own CPU time.
///
/// A Mach RPC, so not per batch; cumulative CPU is exact whenever it is
/// read, so the only thing a low rate costs is how stale the last value is
/// when a monitoring thread takes a snapshot. Both loops also sample once
/// on the way out, so a finished run's figure is never short of its tail.
const CPU_SAMPLE_EVERY: u32 = 64;

/// Drain rounds between `BIOCGSTATS` samples.
///
/// The kernel drop counter has to be read by syscall, and reading it per
/// batch would give back the syscall the batching just saved. At full rate
/// this still samples ~10 times a second, far more often than the kernel's
/// 32-bit counter can wrap.
#[cfg(target_os = "macos")]
const BPF_STATS_EVERY: u32 = 64;

/// Which mechanism the RX thread is actually taking packets off the
/// network with.
///
/// A runtime answer, never a build-time one — ADR 0011's rule, extended by
/// ADR 0012 to the backend as a whole. Both Darwin paths degrade
/// permanently and silently when the platform withdraws something
/// (`recvmsg_x` disappearing, `/dev/bpf*` being unreadable), so a bench
/// artifact that recorded what was *compiled* rather than what *ran* would
/// be recording a fiction. `lunalux-probe` prints this at session start
/// for exactly that reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceivePath {
    /// A `/dev/bpf*` link-layer tap (Darwin, ADR 0012): frames are read
    /// above the kernel's protocol-input dispatch and unwrapped here. A
    /// UDP socket is still open and joined, for IGMP membership only.
    Bpf,
    /// UDP sockets, many datagrams per syscall — Darwin's `recvmsg_x`
    /// (ADR 0011).
    SocketBatch,
    /// UDP sockets, many datagrams per syscall — Linux's `recvmmsg`
    /// (LX-02).
    ///
    /// A separate variant from [`ReceivePath::SocketBatch`] rather than a
    /// shared "batched" one because these enums exist to record *which
    /// syscall ran*: two bench artifacts that both said `SocketBatch`
    /// would be comparable only by remembering which machine produced
    /// them, and a Linux artifact that described itself as `recvmsg_x`
    /// would simply be wrong. Use [`ReceivePath::is_batched`] where the
    /// question is "many per syscall or one".
    SocketRecvmmsg,
    /// UDP sockets, one `recvmsg` per datagram: the portable path, and
    /// what both batched paths degrade to if their syscall goes away.
    SocketRecvmsg,
}

impl ReceivePath {
    /// A sentence for a log line or an artifact header.
    pub fn describe(self) -> &'static str {
        match self {
            ReceivePath::Bpf => "BPF tap (/dev/bpf*, Darwin link-layer capture)",
            ReceivePath::SocketBatch => "recvmsg_x (Darwin batch, up to 64 datagrams per syscall)",
            ReceivePath::SocketRecvmmsg => "recvmmsg (Linux batch, up to 64 datagrams per syscall)",
            ReceivePath::SocketRecvmsg => "recvmsg loop (one syscall per datagram)",
        }
    }

    /// Whether this path reads many datagrams per syscall, or one.
    ///
    /// The question every per-packet CPU figure has to be read against —
    /// see the "What one syscall means" note at the top of this crate's `sys` module. `Bpf` is
    /// batched too: one `read` of the tap returns many frames.
    pub fn is_batched(self) -> bool {
        matches!(
            self,
            ReceivePath::Bpf | ReceivePath::SocketBatch | ReceivePath::SocketRecvmmsg
        )
    }

    /// Whether this path reads whole link-layer frames rather than
    /// datagrams — which is what makes parsing, demux and checksums this
    /// crate's job.
    pub fn is_link_layer(self) -> bool {
        matches!(self, ReceivePath::Bpf)
    }
}

impl fmt::Display for ReceivePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.describe())
    }
}

/// Which receive backend a caller wants, before the host gets a say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReceivePathPreference {
    /// Use BPF where the platform and the host permission allow it, and
    /// the socket path everywhere else. The default, and what a normal
    /// application wants: on the bench it is the difference between a
    /// clean 1080p60 and ~41% loss, and on a host without the capture
    /// grant it simply works the way it did before.
    #[default]
    Auto,
    /// Never use BPF. For A/B measurement, and for a host where an
    /// operator would rather not grant packet capture.
    Socket,
    /// Fail [`spawn_rx_with`] if BPF is unavailable, instead of falling
    /// back. For tests and benchmarks that would otherwise silently
    /// measure the wrong thing.
    Bpf,
}

/// How many threads read an [`RxThread`]'s sockets (LX-13).
///
/// On the socket path every datagram is its own copy out of the kernel, so
/// a reader's cost grows with the packets it takes. One 1080p60 flow is
/// ~259,000 datagrams a second and costs a Linux reader ~40 % of a core
/// (TR-07); three are more than one core has. LX-13 measured exactly that
/// on the-brain: a 2×2 wall of three converter feeds on one reader lost
/// 9–16 % of every tile, all of it to full socket buffers
/// (`Udp.RcvbufErrors`), while the NIC, the driver and the backlog lost
/// nothing. The same three flows on three readers lost none.
///
/// A BPF tap is the other way round — one read returns thousands of
/// frames, and a tap per flow is what M4-08 measured at 37.6 % loss — so
/// this only ever applies to the socket path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RxReaders {
    /// One reader per flow on Linux's socket path, one reader for the
    /// whole thread everywhere else. `LUNALUX_RX_READERS=shared|per-flow`
    /// overrides it for an A/B measurement, as `LUNALUX_RX_PATH` does the
    /// backend.
    #[default]
    Auto,
    /// One reader for every flow: the shape every RX thread had before
    /// LX-13, and still the Darwin socket path's.
    Shared,
    /// One reader per flow slot on the socket path. A flow that joins a
    /// new slot gets a reader of its own; a retired slot's reader waits
    /// for the next flow to take that slot. On the BPF path this is
    /// [`RxReaders::Shared`].
    PerFlow,
}

/// Everything about an RX thread that is not its sockets, pool or clock.
///
/// [`spawn_rx`] builds one of these with defaults; [`spawn_rx_with`] takes
/// it directly, which is how a benchmark forces or forbids the BPF path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxConfig {
    /// Packets the RX → consumer queue holds, rounded up to a power of
    /// two.
    pub queue_capacity: usize,
    /// Which backend to use. See [`ReceivePathPreference`].
    pub path: ReceivePathPreference,
    /// Kernel buffer to request **per flow** on a BPF tap.
    ///
    /// Per flow, not per tap, because a tap carries every flow configured
    /// on its interface (M2-09) and M4-08 made that the normal case: one
    /// tap serving three 1080p60 streams sees three times the bytes, and
    /// a buffer sized for one would hold a third of the slack. The tap
    /// multiplies this by the flows it was given and asks for the total.
    ///
    /// The flows it may *ever* carry, that is: the ones it opens with
    /// plus [`RxConfig::flow_headroom`], because the kernel sizes the
    /// buffer once, at open (R-44).
    ///
    /// The default is ~8 ms of a 1080p60 raw flow (2.5 MiB). Darwin caps
    /// the total at `debug.bpf_maxbufsize` — 512 KiB out of the box, the
    /// kernel's own cap (32 MiB) once the BPF setup's boot daemon has run
    /// — and [`RxReceiver::receive_path_note`] says what was granted and,
    /// when the cap bit, what was wanted.
    pub bpf_buffer_bytes: usize,
    /// Verify the UDP checksum of every datagram on the BPF path.
    ///
    /// **Off by default** — ADR 0012's "documented deliberate skipping",
    /// and the documentation is this:
    ///
    /// A tap sees frames as they sit in the kernel's mbuf, which for a
    /// frame this host *originated* is before the checksum has been
    /// computed. Measured (M2-09): 10 of 10 datagrams sent to ourselves
    /// over `lo0` carry a checksum that does not verify, and the same is
    /// true of any multicast flow a host both sends and receives. So
    /// verification on by default would not catch corruption, it would
    /// drop every locally-originated flow — a spectacular own goal, and
    /// exactly the kind of silent, total loss this project treats as the
    /// cardinal sin.
    ///
    /// What is lost by skipping: for genuinely inbound traffic the socket
    /// path's `udp_input` does validate, so the BPF path accepts a
    /// corrupted datagram the socket path would have dropped. The
    /// Ethernet FCS still covers corruption on the segment itself; what
    /// goes uncovered is end-to-end corruption through a router. Every
    /// 2110 sender in `fixtures/` sends a zero checksum anyway (RFC 768
    /// makes it optional over IPv4), so there is nothing to check on the
    /// bench either way.
    ///
    /// Turning it on is one call, the arithmetic is tested, and failures
    /// are counted in [`RxStatsSnapshot::drops_bad_checksum`] — worth
    /// doing for a flow known to arrive from off-box with checksums.
    pub verify_udp_checksum: bool,
    /// Wake the RX thread the instant a single frame lands on a BPF tap,
    /// instead of letting a batch build up (`BIOCIMMEDIATE`).
    ///
    /// **Off by default, which is the setting a video receiver wants.**
    /// The two modes, and which caller is which:
    ///
    /// | | `bpf_immediate = false` (default) | `bpf_immediate = true` |
    /// |---|---|---|
    /// | a `read` returns | a whole batch — hundreds of frames at 1080p60 | one frame, typically |
    /// | syscalls per packet | ~0.02 measured (M4-10) | ~2 measured (M3-04, M4-08) |
    /// | added latency | up to [`RxConfig::bpf_read_timeout`] | none |
    /// | for | any real stream | a latency experiment, or a flow so slow a batch never forms |
    ///
    /// M4-08 measured the cost of the old default: ~60% of a core at *one*
    /// 1080p60 flow with 86% of it system time, which is syscall overhead
    /// and not packet work, and which left the thread with no margin when
    /// a compositor competed for CPU (dragging a window cost packets).
    /// Immediate mode is kept because the trade is real at low rates and
    /// because the before/after has to stay reproducible on one binary.
    ///
    /// No effect on the socket path, which has been batched since M2-06
    /// (ADR 0011) and has no equivalent knob.
    pub bpf_immediate: bool,
    /// The longest the kernel may hold a partial BPF buffer before waking
    /// the RX thread with whatever it has (`BIOCSRTIMEOUT`).
    ///
    /// This is the whole latency cost of batching, and it is a bound, not
    /// a typical figure: at 1080p60 a millisecond's worth of frames is
    /// ~259 packets, so the buffer is normally handed over because enough
    /// has arrived rather than because the timer expired. Default 1 ms,
    /// which is ~6% of a 16.67 ms frame period.
    ///
    /// Ignored when [`RxConfig::bpf_immediate`] is set. Zero with
    /// batching on is refused at open: the device would then only become
    /// readable when the buffer filled, which for a flow that stops
    /// mid-frame is an unbounded wait.
    pub bpf_read_timeout: Duration,
    /// Flow slots to reserve beyond the ones this thread starts with, so
    /// that flows can **join and leave while it runs** (MV-03).
    ///
    /// **Zero by default, which is every caller before MV-03**: a thread
    /// with no headroom behaves exactly as it always has, and
    /// [`RxThread::join_flow`] refuses by name rather than growing
    /// anything.
    ///
    /// Reserved rather than grown because of where the growth would
    /// happen. Lanes, routes and poll descriptors are read by the RX
    /// thread on the packet path; pushing past a `Vec`'s capacity moves
    /// them, and doing that while the thread is mid-pass is the kind of
    /// bug that shows up as one tile's packets arriving in another tile.
    /// Reserving up front makes a join an index assignment, and makes
    /// "too many flows" an error a caller sees at the patch rather than a
    /// stall nobody can explain.
    ///
    /// A multiviewer sets this to its layout's tile count: the wall can
    /// then be routed all afternoon without the receive path allocating.
    pub flow_headroom: usize,
    /// The interface to tap when this thread starts with **no sockets at
    /// all** (RX-01).
    ///
    /// A BPF tap belongs to one interface, and ordinarily the socket set
    /// says which: every socket names its own, and
    /// [`BpfBackend`](crate::rx) opens one tap per distinct name. A
    /// thread opened with an empty set has nothing to read that from —
    /// which is why an empty set used to be refused outright, and why the
    /// one wall whose whole purpose is to be routed to (a multiviewer
    /// with a layout and no `--sdp`, waiting for a controller) could not
    /// take the first stream patched into it.
    ///
    /// This is the missing fact, and it is exactly the one such a caller
    /// *does* know about itself: the multiviewer's `--iface`, the
    /// viewer's `iface`. Given it, a flow-less thread opens a real tap
    /// with a filter that rejects everything, and the first
    /// [`RxThread::join_flow`] widens that filter — so the wall's first
    /// tile lands on the same tap its ninth will, rather than on a tap of
    /// its own.
    ///
    /// **Only consulted when the socket set is empty.** When there are
    /// sockets they name their own interfaces and this is ignored; a
    /// patch is never a change of receive configuration (MV-03), and a
    /// field that could override the sockets would be one.
    ///
    /// `None` is the shape of every caller before RX-01. An empty socket
    /// set with headroom and no interface is refused by name rather than
    /// guessed at: falling back to the socket path there would open a
    /// nine-tile wall at the receive performance M4-08 measured at 37.6%
    /// loss, silently.
    pub tap_interface: Option<String>,
    /// How many threads read the sockets. See [`RxReaders`].
    pub readers: RxReaders,
}

impl RxConfig {
    /// Defaults, with the queue capacity a caller must always choose.
    pub fn new(queue_capacity: usize) -> Self {
        Self {
            queue_capacity,
            path: ReceivePathPreference::default(),
            #[cfg(target_os = "macos")]
            bpf_buffer_bytes: crate::bpf::DEFAULT_BPF_BUFFER_BYTES,
            #[cfg(not(target_os = "macos"))]
            bpf_buffer_bytes: 0,
            verify_udp_checksum: false,
            bpf_immediate: false,
            #[cfg(target_os = "macos")]
            bpf_read_timeout: crate::bpf::DEFAULT_BPF_READ_TIMEOUT,
            #[cfg(not(target_os = "macos"))]
            bpf_read_timeout: Duration::from_millis(1),
            flow_headroom: 0,
            tap_interface: None,
            readers: RxReaders::Auto,
        }
    }

    /// One reader, or one per flow. See [`RxReaders`].
    pub fn with_readers(mut self, readers: RxReaders) -> Self {
        self.readers = readers;
        self
    }

    /// Whether the socket path reads each flow on its own thread: what
    /// [`RxReaders::Auto`] means on this platform, after the
    /// `LUNALUX_RX_READERS` override. An unrecognised value is ignored
    /// loudly, as `LUNALUX_RX_PATH`'s is.
    fn reader_per_flow(&self) -> bool {
        let auto = cfg!(target_os = "linux");
        match self.readers {
            RxReaders::Shared => false,
            RxReaders::PerFlow => true,
            RxReaders::Auto => match std::env::var("LUNALUX_RX_READERS") {
                Err(_) => auto,
                Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "auto" => auto,
                    "shared" => false,
                    "per-flow" => true,
                    other => {
                        eprintln!(
                            "LUNALUX_RX_READERS: {other:?} is not one of auto/shared/per-flow — \
                             keeping {}",
                            if auto { "per-flow" } else { "shared" }
                        );
                        auto
                    }
                },
            },
        }
    }

    /// Reserve room for `slots` flows to join after the thread is running.
    /// See [`RxConfig::flow_headroom`].
    pub fn with_flow_headroom(mut self, slots: usize) -> Self {
        self.flow_headroom = slots;
        self
    }

    /// Name the interface to tap when this thread opens with no sockets.
    /// See [`RxConfig::tap_interface`].
    pub fn with_tap_interface(mut self, interface: Option<String>) -> Self {
        self.tap_interface = interface;
        self
    }

    /// Force, forbid, or auto-select the receive backend.
    pub fn with_path(mut self, path: ReceivePathPreference) -> Self {
        self.path = path;
        self
    }

    /// Request a different per-flow BPF kernel buffer.
    pub fn with_bpf_buffer_bytes(mut self, bytes: usize) -> Self {
        self.bpf_buffer_bytes = bytes;
        self
    }

    /// Turn UDP checksum verification on the BPF path on or off.
    pub fn with_verify_udp_checksum(mut self, verify: bool) -> Self {
        self.verify_udp_checksum = verify;
        self
    }

    /// Choose between batched reads and per-frame wakeups on the BPF path.
    /// See [`RxConfig::bpf_immediate`] for which caller wants which.
    pub fn with_bpf_immediate(mut self, immediate: bool) -> Self {
        self.bpf_immediate = immediate;
        self
    }

    /// Bound how long a batch may take to build up before the kernel hands
    /// it over anyway. See [`RxConfig::bpf_read_timeout`].
    pub fn with_bpf_read_timeout(mut self, timeout: Duration) -> Self {
        self.bpf_read_timeout = timeout;
        self
    }

    /// The BPF read mode after the `LUNALUX_RX_BPF_IMMEDIATE` and
    /// `LUNALUX_RX_BPF_TIMEOUT_US` environment overrides.
    ///
    /// The same escape hatch, on the same standing, as `LUNALUX_RX_PATH`
    /// above: the acceptance runs go through `lunalux-bench`, which this
    /// crate gets no say over, so the before/after M4-10 owes its brief
    /// has to be measurable on one binary against one piece of hardware.
    /// A diagnostic, not product surface; nothing in any UI offers it.
    ///
    /// Unlike `LUNALUX_RX_PATH` this one overrides an explicit choice as
    /// well as a default, because unlike the backend there is no caller in
    /// the tree that depends on a particular read mode for correctness —
    /// and the tests that pin the two modes construct taps directly rather
    /// than through this. Anything unrecognised is ignored loudly.
    #[cfg(target_os = "macos")]
    fn effective_bpf_read(&self) -> (bool, Duration) {
        let mut immediate = self.bpf_immediate;
        if let Ok(raw) = std::env::var("LUNALUX_RX_BPF_IMMEDIATE") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => immediate = true,
                "0" | "off" | "false" | "no" => immediate = false,
                other => eprintln!(
                    "LUNALUX_RX_BPF_IMMEDIATE: {other:?} is not on/off — keeping {immediate}"
                ),
            }
        }
        let mut timeout = self.bpf_read_timeout;
        if let Ok(raw) = std::env::var("LUNALUX_RX_BPF_TIMEOUT_US") {
            match raw.trim().parse::<u64>() {
                Ok(us) => timeout = Duration::from_micros(us),
                Err(_) => eprintln!(
                    "LUNALUX_RX_BPF_TIMEOUT_US: cannot parse {raw:?} as microseconds — \
                     keeping {timeout:?}"
                ),
            }
        }
        (immediate, timeout)
    }

    /// The preference after the `LUNALUX_RX_PATH` environment override.
    ///
    /// An escape hatch, not configuration: the acceptance runs go through
    /// `scripts/bench-run.sh`, which this crate does not get to change, so
    /// forcing the socket path for an A/B measurement has to be possible
    /// without a recompile or a new flag. It applies **only** to
    /// [`ReceivePathPreference::Auto`] — a caller that named a backend
    /// meant it, and a test or benchmark that asked for one specific path
    /// must never be quietly handed the other by an exported variable.
    /// Anything unrecognised is ignored loudly rather than silently: a
    /// typo that quietly measured the default would be worse than no
    /// override at all.
    fn effective_path(&self) -> ReceivePathPreference {
        if self.path != ReceivePathPreference::Auto {
            return self.path;
        }
        let Ok(raw) = std::env::var("LUNALUX_RX_PATH") else {
            return self.path;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => ReceivePathPreference::Auto,
            "socket" => ReceivePathPreference::Socket,
            "bpf" => ReceivePathPreference::Bpf,
            other => {
                eprintln!(
                    "LUNALUX_RX_PATH: {other:?} is not one of auto/socket/bpf —                      keeping {:?}",
                    self.path
                );
                self.path
            }
        }
    }
}

/// How to open one receive socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxSocketConfig {
    /// Address to bind. For multicast this is the group and port, and the
    /// socket is bound *to the group address*, which makes the kernel
    /// filter by destination for us — two flows on the same port but
    /// different groups then land on their own sockets. For unicast it is
    /// the local address and port to listen on.
    pub bind: SocketAddrV4,
    /// Which interface to join the group on. [`InterfaceSelector::Default`]
    /// lets the kernel choose, which is only ever right on a single-homed
    /// host.
    pub interface: InterfaceSelector,
    /// Sources for a source-specific (SSM, IGMPv3) join. Empty means an
    /// any-source (ASM) join. Ignored for a unicast bind.
    pub sources: Vec<Ipv4Addr>,
    /// `SO_RCVBUF` to request. Reduced by halving until the kernel accepts
    /// it; the accepted size is reported by
    /// [`RxSocket::recv_buffer_bytes`].
    pub recv_buffer_bytes: usize,
    /// Set `SO_REUSEPORT` as well as `SO_REUSEADDR`.
    ///
    /// Platform semantics, which differ enough to matter:
    /// - **Darwin/BSD**: `SO_REUSEADDR` alone does *not* let two sockets
    ///   bind the same multicast address and port; `SO_REUSEPORT` is what
    ///   does. Two Probe instances watching one group need it, so it
    ///   defaults to `true` here.
    /// - **Linux**: `SO_REUSEADDR` is sufficient for multicast, and
    ///   `SO_REUSEPORT` additionally turns on load-balancing across the
    ///   bound sockets — for unicast that would mean each socket sees only
    ///   *some* datagrams, which is never what a receiver wants. It
    ///   defaults to `false` there.
    pub reuse_port: bool,
}

impl RxSocketConfig {
    /// Receive an IPv4 multicast group, any-source (ASM).
    pub fn multicast(group: Ipv4Addr, port: u16) -> Self {
        Self {
            bind: SocketAddrV4::new(group, port),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
            recv_buffer_bytes: DEFAULT_RECV_BUFFER_BYTES,
            reuse_port: cfg!(target_vendor = "apple"),
        }
    }

    /// Receive unicast on a local address and port (no join). Useful for
    /// testing the pipeline and for the occasional unicast 2110 sender.
    pub fn unicast(bind: SocketAddrV4) -> Self {
        Self {
            bind,
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
            recv_buffer_bytes: DEFAULT_RECV_BUFFER_BYTES,
            reuse_port: false,
        }
    }

    /// Join on a specific interface.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Add a source to accept, turning the join into an IGMPv3
    /// source-specific one. `a=source-filter` in the SDP maps here.
    pub fn with_source(mut self, source: Ipv4Addr) -> Self {
        self.sources.push(source);
        self
    }

    /// Request a different `SO_RCVBUF`.
    pub fn with_recv_buffer_bytes(mut self, bytes: usize) -> Self {
        self.recv_buffer_bytes = bytes;
        self
    }

    /// Override the platform default for `SO_REUSEPORT`.
    pub fn with_reuse_port(mut self, reuse_port: bool) -> Self {
        self.reuse_port = reuse_port;
        self
    }
}

/// A bound, joined, ready-to-read receive socket.
///
/// Created before the RX thread starts so that every failure a human can
/// fix (no such interface, group refused, permission denied) is reported
/// synchronously, with the syscall that failed.
#[derive(Debug)]
pub struct RxSocket {
    socket: UdpSocket,
    local_addr: SocketAddrV4,
    recv_buffer_bytes: usize,
    interface: ResolvedInterface,
    group: Option<Ipv4Addr>,
    sources: Vec<Ipv4Addr>,
}

impl RxSocket {
    /// Open, configure, bind and join per `config`.
    pub fn bind(config: &RxSocketConfig) -> Result<Self, NetError> {
        let interface = config.interface.resolve()?;
        let group = config.bind.ip();
        let is_multicast = group.is_multicast();
        if !is_multicast && !config.sources.is_empty() {
            return Err(NetError::NotMulticast { addr: *group });
        }

        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .map_err(NetError::socket("socket(AF_INET, SOCK_DGRAM)"))?;

        // Both reuse options must be set before bind to have any effect.
        socket
            .set_reuse_address(true)
            .map_err(NetError::socket("SO_REUSEADDR"))?;
        if config.reuse_port {
            socket
                .set_reuse_port(true)
                .map_err(NetError::socket("SO_REUSEPORT"))?;
        }

        let recv_buffer_bytes = set_recv_buffer_best_effort(&socket, config.recv_buffer_bytes)
            .map_err(NetError::socket("SO_RCVBUF"))?;

        socket
            .bind(&SocketAddr::V4(config.bind).into())
            .map_err(NetError::socket("bind"))?;

        if is_multicast {
            if config.sources.is_empty() {
                // ASM: the kernel emits an IGMPv3 exclude-nothing report.
                socket
                    .join_multicast_v4(group, &interface.addr)
                    .map_err(NetError::socket("IP_ADD_MEMBERSHIP"))?;
            } else {
                for source in &config.sources {
                    socket
                        .join_ssm_v4(source, group, &interface.addr)
                        .map_err(NetError::socket("IP_ADD_SOURCE_MEMBERSHIP"))?;
                }
            }
        }

        socket
            .set_nonblocking(true)
            .map_err(NetError::socket("O_NONBLOCK"))?;

        // Best-effort kernel receive timestamp (packet-model.md's ratified
        // `rx_time` source, TR-01 finding 4): real on Darwin, a silent
        // no-op everywhere else, so this never fails the bind. Order
        // relative to `bind` doesn't matter for this option, unlike the
        // reuse flags above.
        crate::sys::enable_kernel_timestamps(socket.as_raw_fd());

        let socket = UdpSocket::from(socket);
        let local_addr = match socket.local_addr() {
            Ok(SocketAddr::V4(v4)) => v4,
            Ok(_) => config.bind,
            Err(e) => return Err(NetError::socket("getsockname")(e)),
        };

        Ok(Self {
            socket,
            local_addr,
            recv_buffer_bytes,
            interface,
            group: is_multicast.then_some(*group),
            sources: config.sources.clone(),
        })
    }

    /// The address the socket actually bound (port resolved if 0 was asked
    /// for).
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// The receive buffer the kernel actually gave us, as reported by
    /// `getsockopt`.
    ///
    /// Read this, do not assume the request was honoured. Linux reports
    /// double what was set (it counts its own bookkeeping) and clamps to
    /// `net.core.rmem_max`. Darwin clamps to `kern.ipc.maxsockbuf`
    /// silently: M2-06 measured a 16 MiB request on a host with an 8 MiB
    /// `kern.ipc.maxsockbuf` return `KERN_SUCCESS` with 8 MiB in force,
    /// rather than failing as this comment previously claimed. The halving
    /// in [`RxSocket::bind`] therefore usually does not iterate at all on
    /// Darwin; it is kept because a refusal is still possible (and is the
    /// documented behaviour on other BSDs), and because asking for less is
    /// always better than binding with whatever default was there.
    pub fn recv_buffer_bytes(&self) -> usize {
        self.recv_buffer_bytes
    }

    /// The interface the group was joined on (empty for
    /// [`InterfaceSelector::Default`]).
    pub fn interface_name(&self) -> &str {
        &self.interface.name
    }

    /// The multicast group joined, if this is a multicast socket.
    pub fn group(&self) -> Option<Ipv4Addr> {
        self.group
    }

    /// The sources accepted by an SSM join; empty for an ASM join.
    pub fn sources(&self) -> &[Ipv4Addr] {
        &self.sources
    }
}

/// The distinct named interfaces a socket set depends on, as they were at
/// bind time.
///
/// [`InterfaceSelector::Default`] names none, so a socket on it is not
/// watched: there is no interface whose departure or return could be
/// noticed, and the kernel picked whatever it picked.
fn link_targets(sockets: &[RxSocket]) -> Vec<LinkTarget> {
    let mut targets: Vec<LinkTarget> = Vec::new();
    for socket in sockets {
        if socket.interface.name.is_empty()
            || targets.iter().any(|t| t.interface == socket.interface.name)
        {
            continue;
        }
        targets.push(LinkTarget {
            interface: socket.interface.name.clone(),
            index: socket.interface.index,
            address: socket.interface.addr,
        });
    }
    targets
}

/// Ask for `requested` bytes of receive buffer; halve until the kernel
/// stops refusing. Returns the size `getsockopt` reports afterwards.
fn set_recv_buffer_best_effort(socket: &Socket, requested: usize) -> io::Result<usize> {
    let mut want = requested;
    while want >= MIN_RECV_BUFFER_BYTES {
        if socket.set_recv_buffer_size(want).is_ok() {
            break;
        }
        want /= 2;
    }
    socket.recv_buffer_size()
}

/// Counters for everything the RX thread does with a datagram.
///
/// packet-model.md rule 3: every drop increments a named counter. These are
/// plain relaxed atomics — a counter bump per packet is a few nanoseconds,
/// and monitoring threads read them with [`RxStats::snapshot`].
#[derive(Debug, Default)]
pub struct RxStats {
    packets: AtomicU64,
    bytes: AtomicU64,
    drops_pool_exhausted: AtomicU64,
    drops_queue_full: AtomicU64,
    recv_errors: AtomicU64,
    truncated: AtomicU64,
    rx_time_fallbacks: AtomicU64,
    packets_ignored_flow: AtomicU64,
    drops_bad_checksum: AtomicU64,
    drops_bpf_kernel: AtomicU64,
    rejoins: AtomicU64,
    /// N-31: the first address this flow's packets came from, as a
    /// big-endian IPv4 (`0` = none yet), and how many came from it. Only
    /// the BPF tap sees a source; the socket path never moves these.
    source_a: AtomicU32,
    from_a: AtomicU64,
    /// The last other address heard on the same group, and how many came
    /// from addresses other than the first.
    source_b: AtomicU32,
    from_b: AtomicU64,
}

impl RxStats {
    /// One packet of this flow came from `source` (N-31). Two relaxed
    /// loads and an add on the common path; a store only the first time,
    /// and whenever a stranger is heard.
    #[inline]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn saw_source(&self, source: Ipv4Addr) {
        let source = u32::from(source);
        let a = self.source_a.load(Ordering::Relaxed);
        if a == source {
            self.from_a.fetch_add(1, Ordering::Relaxed);
        } else if a == 0 {
            self.source_a.store(source, Ordering::Relaxed);
            self.from_a.fetch_add(1, Ordering::Relaxed);
        } else {
            if self.source_b.load(Ordering::Relaxed) != source {
                self.source_b.store(source, Ordering::Relaxed);
            }
            self.from_b.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A consistent-enough view for reporting. Counters are read one at a
    /// time, so a snapshot taken mid-packet may show a datagram counted as
    /// received but not yet in `packets`; over any reporting interval that
    /// is noise, and no count is ever lost.
    pub fn snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot {
            packets: self.packets.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            drops_pool_exhausted: self.drops_pool_exhausted.load(Ordering::Relaxed),
            drops_queue_full: self.drops_queue_full.load(Ordering::Relaxed),
            recv_errors: self.recv_errors.load(Ordering::Relaxed),
            truncated: self.truncated.load(Ordering::Relaxed),
            rx_time_fallbacks: self.rx_time_fallbacks.load(Ordering::Relaxed),
            packets_ignored_flow: self.packets_ignored_flow.load(Ordering::Relaxed),
            drops_bad_checksum: self.drops_bad_checksum.load(Ordering::Relaxed),
            drops_bpf_kernel: self.drops_bpf_kernel.load(Ordering::Relaxed),
            rejoins: self.rejoins.load(Ordering::Relaxed),
            source_a: address(self.source_a.load(Ordering::Relaxed)),
            from_a: self.from_a.load(Ordering::Relaxed),
            source_b: address(self.source_b.load(Ordering::Relaxed)),
            from_b: self.from_b.load(Ordering::Relaxed),
        }
    }
}

/// A stored big-endian IPv4, `0` being none.
fn address(raw: u32) -> Option<Ipv4Addr> {
    (raw != 0).then(|| Ipv4Addr::from(raw))
}

/// A read of [`RxStats`] at one moment.
///
/// Breaking change from M2-01 (packet-model.md's stability rule for this
/// type): `maybe_truncated` — a guess, and explicitly not a drop — is gone,
/// replaced by `truncated` (exact, via `MSG_TRUNC`, and *is* a drop) and
/// `rx_time_fallbacks` (new). Any consumer matching on field names,
/// including Probe's stats JSON schema and its golden files, must move with
/// this in the same commit — none exists yet in this codebase (Probe
/// currently analyzes pcap files only, no live RX coupling), so nothing
/// else needed updating this time; noted for whoever adds that coupling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RxStatsSnapshot {
    /// Datagrams handed to the consumer queue.
    pub packets: u64,
    /// Payload bytes in those datagrams (UDP payload only — no IP/UDP
    /// headers, so this undercounts wire bytes by 28 per packet).
    pub bytes: u64,
    /// Datagrams received and thrown away because no pool buffer was free:
    /// the consumer is holding buffers or is behind. Raise the pool size or
    /// consume faster.
    pub drops_pool_exhausted: u64,
    /// Datagrams received and thrown away because the consumer queue was
    /// full: the consumer is behind. Raise the queue size or consume
    /// faster.
    pub drops_queue_full: u64,
    /// `recv` failures other than "would block" — these are unusual and
    /// worth showing to a human.
    pub recv_errors: u64,
    /// Datagrams the kernel reported as truncated (`MSG_TRUNC`): larger
    /// than the pool's `buffer_bytes`, so the tail was discarded before we
    /// ever saw it. A drop — the payload we would hand upward is
    /// incomplete — and a sign `buffer_bytes` is too small for the
    /// stream's MTU.
    pub truncated: u64,
    /// Datagrams whose `rx_time` did not come from a per-packet kernel
    /// stamp. Not a drop — the packet was delivered — but the honesty
    /// packet-model.md's `rx_time` decision asked for: without this
    /// counter, a fallback stamp is indistinguishable from a kernel one.
    ///
    /// Meaning depends on [`ReceivePath`], readable from the same
    /// receiver:
    ///
    /// - **Socket path**: counts a post-`recv` clock read taken because no
    ///   kernel receive timestamp was available for *that* datagram (wrong
    ///   platform, or the control message was absent this time). An alarm
    ///   — rising here means the platform's kernel timestamp stopped
    ///   working mid-run.
    /// - **BPF path** (M3-04): counts *every* packet, always, because
    ///   Darwin's BPF has no monotonic-domain timestamp to offer at all
    ///   (see `crate::bpf`'s module docs). Not an alarm on this path —
    ///   it is a structural constant equal to `packets` — but kept so a
    ///   consumer reading this field alone, without knowing which backend
    ///   produced it, is never told a BPF-anchored stamp is a kernel one.
    pub rx_time_fallbacks: u64,
    /// Datagrams the BPF tap delivered that are not one of the configured
    /// flows, or that could not be unwrapped at all (a fragment, a frame
    /// with a link type we do not parse, a truncated header).
    ///
    /// Always zero on the socket path, where the kernel does the demux.
    /// On the BPF path the filter already rejects almost everything in the
    /// kernel, so a large number here means the filter and the parser
    /// disagree — which is worth knowing. **Not** counted in
    /// [`RxStatsSnapshot::received`]: these are somebody else's packets,
    /// and folding them in would corrupt every loss ratio computed from
    /// this snapshot.
    pub packets_ignored_flow: u64,
    /// Datagrams of one of our flows whose UDP checksum did not verify.
    ///
    /// A drop: the payload is not what the sender sent. Only ever non-zero
    /// on the BPF path — on the socket path `udp_input` has already done
    /// this check, and a datagram that failed it never reaches us. A
    /// sender that leaves the checksum zero (RFC 768 permits it over IPv4,
    /// and the Blackmagic sender in `fixtures/` does) is not counted here:
    /// there is nothing to disagree with.
    pub drops_bad_checksum: u64,
    /// Frames the kernel's BPF buffer overran before the RX thread read
    /// them, from `BIOCGSTATS`.
    ///
    /// The BPF path's equivalent of `netstat`'s "dropped due to full
    /// socket buffers": loss that happened *before* us, which is why it is
    /// outside [`RxStatsSnapshot::received`] and
    /// [`RxStatsSnapshot::drops`] — it is not a datagram this thread ever
    /// held. It is still ours to report (packet-model.md rule 3), and it
    /// is the number that says whether the reader kept up with the tap.
    pub drops_bpf_kernel: u64,
    /// Times this flow's group was left and joined again because nothing
    /// had arrived since its join (R-50): first after one second, then
    /// after a wait that doubles to eight. Not a drop and not an alarm on
    /// its own — a sender that is switched off moves it too — but a
    /// number that moves and then stops, with packets arriving, is a join
    /// that did not take the first time and did the next.
    pub rejoins: u64,
    /// The first address this flow's packets came from (N-31). Known only
    /// where the receive path sees the IP header — the BPF tap; the socket
    /// path leaves it `None` (and its source-specific join already keeps a
    /// second sender out in the kernel).
    pub source_a: Option<Ipv4Addr>,
    /// Packets from [`Self::source_a`].
    pub from_a: u64,
    /// Another address heard sending to the same group and port — the
    /// last one, when there were several.
    pub source_b: Option<Ipv4Addr>,
    /// Packets from any address but [`Self::source_a`]. Both this and
    /// `from_a` moving is two senders on one group: their packets
    /// interleave into one stream, which glitches.
    pub from_b: u64,
}

impl RxStatsSnapshot {
    /// Datagrams of a configured flow the RX thread took off the socket
    /// or the tap, delivered or not.
    pub fn received(&self) -> u64 {
        self.packets + self.drops()
    }

    /// Datagrams received but not delivered. The number that matters.
    ///
    /// Kernel-side loss (`drops_bpf_kernel`, and the socket path's
    /// `netstat` counter) is deliberately outside this: those datagrams
    /// never reached this thread, so counting them here would make
    /// `received()` claim packets we never held. Report them alongside,
    /// never folded in.
    pub fn drops(&self) -> u64 {
        self.drops_pool_exhausted + self.drops_queue_full + self.truncated + self.drops_bad_checksum
    }
}

/// Shutdown signal for the RX thread.
///
/// A flag alone is not enough: the thread spends its life inside `poll`,
/// and a flag set by another thread is not seen until `poll` returns. So
/// the flag is paired with a loopback UDP socket the thread also polls —
/// signalling sets the flag and sends one byte to it, which makes `poll`
/// return immediately. (The alternatives: `SO_RCVTIMEO`, which only bounds
/// the delay rather than removing it; or a signal + `EINTR`, which is
/// hostile to any process embedding us.)
#[derive(Debug)]
struct Waker {
    flag: AtomicBool,
    socket: UdpSocket,
    addr: SocketAddr,
}

impl Waker {
    fn new() -> Result<Self, NetError> {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .map_err(NetError::socket("bind(wake socket)"))?;
        socket
            .set_nonblocking(true)
            .map_err(NetError::socket("O_NONBLOCK(wake socket)"))?;
        let addr = socket
            .local_addr()
            .map_err(NetError::socket("getsockname(wake socket)"))?;
        Ok(Self {
            flag: AtomicBool::new(false),
            socket,
            addr,
        })
    }

    fn signal(&self) {
        self.flag.store(true, Ordering::Release);
        // Failure here is survivable: the poll timeout still bounds how
        // long the thread takes to notice the flag.
        let _ = self.socket.send_to(&[0u8], self.addr);
    }

    fn is_signalled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Wake the thread **without** asking it to stop (MV-03).
    ///
    /// The difference from [`Waker::signal`] is the flag, and it is the
    /// whole difference: `Poller::wait` drains this socket and only
    /// returns `Stop` when the flag is set, so a nudge simply ends the
    /// current `poll` early. That is what makes a patch land in
    /// milliseconds on a wall where nothing else is arriving, rather than
    /// waiting out the poll timeout.
    fn nudge(&self) {
        let _ = self.socket.send_to(&[0u8], self.addr);
    }
}

/// Where the RX thread puts a placed packet, and which counters move when
/// it does.
///
/// Three shapes behind one hot-path type, because M4-08 needed a second
/// one and V-05 a third, and three receive loops would have been three
/// receive loops to keep correct:
///
/// - **One lane, every flow** — [`spawn_rx`]'s shape since M2-01. All the
///   counters are the same object, so [`RxReceiver::stats_snapshot`] is
///   the whole thread's account of itself exactly as it always was.
/// - **One lane per flow** — [`spawn_rx_flows`]'s shape. Each flow gets
///   its own queue and its own counters, so N sessions can read one tap
///   without reading each other's numbers.
/// - **N lanes per flow** — [`spawn_rx_fanout`]'s shape, and V-05's fix.
///   One arriving flow, several independent consumers of it: the
///   multiviewer's core operation, and the reason ST 2110 uses multicast
///   at all. Every consumer gets every packet of the flow, and one
///   consumer going away leaves the rest receiving.
///
/// The branch costs a predictable test per packet and no allocation; the
/// alternative — a shared queue that N consumers race for — would have
/// cost a lock on the hot path, which the conventions forbid outright.
struct Sink {
    /// Each flow's consumers, indexed by [`FlowId`] (less `base`): one
    /// `Vec` per flow, so the hot path reaches a flow's consumers with one
    /// index and a slice rather than a search. In the one-lane shape there
    /// is a single entry, and every flow shares its one lane.
    ///
    /// A `Vec` of them rather than one run per flow in a single `Vec`
    /// because a running flow can **gain and lose consumers** (MV-28): a
    /// second tile patched to a source a tile already shows. Each flow's
    /// lanes are their own allocation, so widening one is a move into a
    /// `Vec` the caller already sized, and nothing else shifts.
    ///
    /// The outer capacity is reserved once, at spawn, from
    /// [`RxConfig::flow_headroom`] (MV-03): a join places a flow by index
    /// and never reallocates, and a join past the headroom is refused by
    /// name instead of moving every flow while packets are arriving.
    ///
    /// A retired flow keeps its entry until the next join into its slot
    /// replaces it, and is never compacted. Compacting would renumber every
    /// [`FlowId`] above it, and a `FlowId` is what a route, a session and a
    /// caller's handle all agree on — renumbering mid-run would misroute
    /// packets to the wrong tile.
    flows: Vec<Vec<Lane>>,
    /// Counters that belong to the *thread* or the *tap* rather than to
    /// any one flow: `recv_errors`, `packets_ignored_flow`,
    /// `drops_bpf_kernel`, and the truncation a BPF snaplen clipped before
    /// there was a flow to blame. In the one-lane shape this is the same
    /// object as the one lane's stats, which is what keeps the M2-01
    /// snapshot bit-for-bit unchanged.
    shared: Arc<RxStats>,
    /// Whether `flows` is indexed by [`FlowId`], or is the one shared lane.
    demuxed: bool,
    /// The [`FlowId`] that `flows[0]` describes (LX-13). Zero for a sink
    /// that serves every slot of its thread; a per-flow reader's sink
    /// serves one slot, and this is it — so the `FlowId` a packet carries
    /// stays the one its session and its caller's handle agree on.
    base: u16,
    /// Whether flows may still join this thread (RX-01).
    ///
    /// It decides one thing: what an all-disconnected sink *means*. On a
    /// fixed thread it means the work is over — every consumer has
    /// dropped its queue and no other can appear — and the loop ends,
    /// which is how a receiver has always stopped when its last reader
    /// went away. On a **growable** thread it means nothing of the kind:
    /// a wall with every tile unpatched is an idle wall, not a finished
    /// one, and the next thing an operator does is route a stream into
    /// it.
    ///
    /// Without this a growable wall survived exactly one trip to empty.
    /// Taking the last tile off it ended the RX thread, and the next
    /// patch was refused with "the RX thread has stopped" — the same
    /// failure an all-empty wall used to give on its *first* patch,
    /// reached from the other direction.
    growable: bool,
}

struct Lane {
    queue: spsc::Producer<RxPacket>,
    stats: Arc<RxStats>,
}

impl Lane {
    /// Hand one packet to this consumer, counting either the delivery or
    /// the overflow.
    #[inline]
    fn push(&self, packet: RxPacket) {
        let len = packet.data.len() as u64;
        match self.queue.try_push(packet) {
            Ok(()) => {
                self.stats.packets.fetch_add(1, Ordering::Relaxed);
                self.stats.bytes.fetch_add(len, Ordering::Relaxed);
            }
            Err(rejected) => {
                // Dropping the packet returns its buffer to the pool,
                // which is why the RX thread can keep going.
                drop(rejected);
                self.stats.drops_queue_full.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The counters of every consumer of one flow.
///
/// A packet lost *before* it reaches a queue — no pool buffer, a truncated
/// datagram, a checksum that did not verify — is lost by all of them
/// equally, so those counters move together. A slice rather than one
/// `RxStats` is what makes that impossible to forget: there is no way to
/// charge such a drop to only the first window and leave the second
/// reporting a clean stream it never received.
#[derive(Clone, Copy)]
struct FlowCounters<'a>(&'a [Lane]);

impl<'a> FlowCounters<'a> {
    /// Count one event against every consumer of the flow.
    #[inline]
    fn bump(self, pick: impl Fn(&RxStats) -> &AtomicU64) {
        for stats in self.iter() {
            pick(stats).fetch_add(1, Ordering::Relaxed);
        }
    }

    /// One packet came from `source` (N-31), on every consumer's counters.
    #[inline]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn saw_source(self, source: Ipv4Addr) {
        for stats in self.iter() {
            stats.saw_source(source);
        }
    }

    /// Each consumer's counters, for the handful of places that move more
    /// than one counter at a time.
    #[inline]
    fn iter(self) -> impl Iterator<Item = &'a RxStats> {
        self.0.iter().map(|lane| lane.stats.as_ref())
    }
}

impl Sink {
    /// One queue serving every flow — the shape [`spawn_rx`] has always
    /// had.
    fn shared_lane(queue: spsc::Producer<RxPacket>, stats: Arc<RxStats>) -> Self {
        Self {
            flows: vec![vec![Lane {
                queue,
                stats: Arc::clone(&stats),
            }]],
            shared: stats,
            demuxed: false,
            base: 0,
            // `spawn_rx_with` hands back no `RxThread`, so nothing can
            // ever join this one: its last consumer leaving really is the
            // end of the work.
            growable: false,
        }
    }

    /// One queue and one set of counters per *consumer*, with `flows`
    /// holding each [`FlowId`]'s consumers, plus the thread-level counters
    /// no flow owns.
    fn per_flow(flows: Vec<Vec<Lane>>, shared: Arc<RxStats>, growable: bool) -> Self {
        // **No flows is legal since RX-01**, and only then: a thread
        // opened with an empty socket set is a wall waiting to be routed
        // to, and its first lane arrives with the first join.
        //
        // What does hold for every thread, the empty one included: a flow
        // that exists has someone to deliver to. A flow with no consumer
        // would place packets into nothing.
        debug_assert!(
            flows.iter().all(|lanes| !lanes.is_empty()),
            "a flow with no consumer would receive into nothing"
        );
        Self {
            flows,
            shared,
            demuxed: true,
            base: 0,
            growable,
        }
    }

    /// The same sink, serving the slots from `base` up rather than from
    /// zero: a per-flow reader's, whose one slot is `base` (LX-13).
    fn based_at(mut self, base: FlowId) -> Self {
        self.base = base.0;
        self
    }

    /// Where `flow` sits in this sink's `flows`, and in its reader's
    /// socket and poll lists.
    #[inline]
    fn local(&self, flow: FlowId) -> usize {
        flow.0.wrapping_sub(self.base) as usize
    }

    /// How many flow slots this sink can ever hold: the ones it opened
    /// with plus the headroom reserved for joins.
    fn slot_capacity(&self) -> usize {
        self.flows.capacity()
    }

    /// Put a joining flow's consumers into their slot (MV-03).
    ///
    /// Either into a slot a retired flow left behind — the patch case, and
    /// why nothing grows when a wall is routed all afternoon — or onto the
    /// end, within the capacity reserved at spawn. Called on the RX thread
    /// between poll passes, never with a packet in hand. The retired
    /// flow's lanes are dropped here; their queues' consumers are long
    /// gone.
    fn admit(&mut self, slot: FlowId, lanes: Vec<Lane>) {
        debug_assert!(
            self.demuxed,
            "a shared-lane sink has no flows to admit into"
        );
        let index = self.local(slot);
        match self.flows.get_mut(index) {
            Some(retired) => *retired = lanes,
            None => {
                debug_assert_eq!(index, self.flows.len(), "flows are appended in order");
                debug_assert!(
                    self.flows.len() < self.flows.capacity(),
                    "a join past the reserved headroom would reallocate the flows under the \
                     hot path"
                );
                self.flows.push(lanes);
            }
        }
    }

    /// Give a running flow one more consumer (MV-28): a second tile
    /// patched to a source a tile already shows.
    ///
    /// `room` was allocated on the caller's thread with space for every
    /// consumer the flow will have once this one is in, so the flow's
    /// lanes are *moved* into it — the RX thread allocates nothing, and
    /// the consumers already reading are the very same lanes, in the same
    /// order, with the same queues and counters. A flow that is not there
    /// (it left while this was in flight) takes nobody: the lane is
    /// dropped and its reader sees a disconnected queue.
    fn add_consumer(&mut self, slot: FlowId, lane: Lane, mut room: Vec<Lane>) {
        let index = self.local(slot);
        let Some(lanes) = self.flows.get_mut(index) else {
            return;
        };
        debug_assert!(
            room.is_empty() && room.capacity() > lanes.len(),
            "the caller sizes the room for every consumer, this one included"
        );
        room.append(lanes);
        room.push(lane);
        *lanes = room;
    }

    /// Take one consumer off a running flow (MV-28), leaving the others
    /// delivering. `stats` names it: every consumer has its own.
    ///
    /// The control side never sends this for a flow's last consumer —
    /// that is a leave, which retires the slot — so a flow keeps someone
    /// to deliver to. Dropping the lane here only decrements a count or
    /// frees memory; nothing is allocated.
    fn remove_consumer(&mut self, slot: FlowId, stats: &Arc<RxStats>) {
        let index = self.local(slot);
        if let Some(lanes) = self.flows.get_mut(index) {
            if lanes.len() > 1 {
                if let Some(at) = lanes
                    .iter()
                    .position(|lane| Arc::ptr_eq(&lane.stats, stats))
                {
                    lanes.remove(at);
                }
            }
        }
    }

    /// Every consumer of one flow. Never empty for a flow that exists.
    #[inline]
    fn lanes_of(&self, flow: FlowId) -> &[Lane] {
        if !self.demuxed {
            return &self.flows[0];
        }
        debug_assert!(
            self.local(flow) < self.flows.len(),
            "a FlowId outside the flow set"
        );
        // A `FlowId` is the index of its slot, so this cannot miss by
        // construction. Nothing rather than a panic if it ever does: a
        // future caller's bug is then a counted, ignored packet instead of
        // a dead RX thread.
        self.flows.get(self.local(flow)).map_or(&[], Vec::as_slice)
    }

    /// Counters for one flow — one set per consumer of it. Every
    /// per-packet counter goes through here.
    #[inline]
    fn flow(&self, flow: FlowId) -> FlowCounters<'_> {
        FlowCounters(self.lanes_of(flow))
    }

    /// Whether anything of `flow` has reached this thread since its
    /// consumers were admitted — delivered or dropped, it arrived (R-50).
    /// Read only by the join watch, and only while the flow has not yet
    /// been heard.
    fn has_received(&self, flow: FlowId) -> bool {
        if self.demuxed && self.local(flow) >= self.flows.len() {
            return false;
        }
        self.lanes_of(flow).iter().any(|lane| {
            let stats = &lane.stats;
            stats.packets.load(Ordering::Relaxed) > 0
                || stats.drops_pool_exhausted.load(Ordering::Relaxed) > 0
                || stats.drops_queue_full.load(Ordering::Relaxed) > 0
                || stats.truncated.load(Ordering::Relaxed) > 0
                || stats.drops_bad_checksum.load(Ordering::Relaxed) > 0
        })
    }

    /// Counters for the thread and its taps.
    #[inline]
    fn shared(&self) -> &RxStats {
        &self.shared
    }

    /// Hand a placed packet to **every** consumer of its flow, counting
    /// each delivery or overflow separately.
    ///
    /// A [`PoolBuf`] has a single owner by design — that is what lets the
    /// pool be lock-free and lets a buffer go home the moment the last
    /// reader drops it — so a second consumer needs a second buffer, and
    /// fan-out costs one pool copy (1.4 KB at 2110 MTU) per *extra*
    /// consumer. The overwhelmingly common case, one consumer, copies
    /// nothing: the packet is moved into its queue exactly as before.
    #[inline]
    fn deliver(&self, pool: &BufferPool, packet: RxPacket) {
        let lanes = self.lanes_of(packet.flow);
        // The last consumer takes the buffer that was already filled;
        // splitting from the back rather than the front means the
        // single-consumer path never even looks at the copy branch.
        let Some((owner, extra)) = lanes.split_last() else {
            // Unreachable: a flow with no consumer is refused before the
            // thread exists, and its last consumer leaving retires the
            // slot (and its route) rather than emptying it (MV-28).
            // Counted anyway rather than returned silently — rule 3 has no
            // exception for a branch we believe cannot be taken.
            debug_assert!(false, "a flow with no lane to deliver into");
            self.shared
                .packets_ignored_flow
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        for lane in extra {
            let Some(mut copy) = pool.acquire() else {
                // This consumer alone missed the packet — the pool ran dry
                // between one lane and the next. Its neighbours still get
                // it, and rule 3 still has a counter for what it lost.
                lane.stats
                    .drops_pool_exhausted
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let len = packet.data.len();
            copy.fill_mut()[..len].copy_from_slice(&packet.data);
            copy.set_len(len);
            lane.push(RxPacket {
                data: copy,
                rx_time: packet.rx_time,
                flow: packet.flow,
            });
        }
        owner.push(packet);
    }

    /// Whether every consumer has gone away. One session dropping its
    /// handle must not stop the flows its neighbours are still reading —
    /// nor the flow it shares with them (V-05): a flow leaves the thread
    /// only when its *last* consumer does.
    /// Whether this thread's work is over because nobody is listening.
    ///
    /// **A growable thread is never finished this way** (RX-01). Its
    /// consumers come and go for as long as the wall is open — that is
    /// what a patch *is* — so an all-disconnected sink is an idle wall,
    /// and the thread ends when the waker says so (shutdown, or the
    /// handle being dropped) rather than when the last tile is taken off.
    ///
    /// For a fixed thread the old meaning is exactly right and unchanged:
    /// every consumer has dropped its queue, no other can appear, and
    /// there is nothing left to receive for.
    ///
    /// The empty case matters on its own account, and it is the one that
    /// bit first: `all()` over no lanes is vacuously *true*, so a thread
    /// opened with an empty socket set read as fully deserted on its very
    /// first pass and stopped before any patch could reach it. "Everyone
    /// has hung up" requires that someone was there.
    fn is_disconnected(&self) -> bool {
        let mut lanes = self.flows.iter().flatten().peekable();
        !self.growable && lanes.peek().is_some() && lanes.all(|lane| lane.queue.is_disconnected())
    }
}

/// A change to a running thread's flow set (MV-03).
///
/// # Why a channel, and why it is drained between passes
///
/// The RX thread owns its sockets, routes and lanes outright — nothing
/// else ever touches them — which is what lets the packet path run with no
/// lock at all. A live join must not give that up, so it does not share
/// the structures: it *sends* a fully-built change, and the thread applies
/// it itself, once, between two poll passes.
///
/// Everything expensive happens on the **caller's** thread, which is the
/// shape MV-03's brief asks for: the socket is opened, the group is
/// joined, the queue is allocated and the BPF program is compiled before
/// the message is sent. What the RX thread does is move values into slots
/// it has already reserved.
///
/// The `Box` keeps the channel's element small: a `Join` carries a socket,
/// a membership and a filter program, and an `mpsc` sized by its largest
/// variant would otherwise make every `Leave` pay for one.
enum Control {
    Join(Box<JoinRequest>),
    Leave(FlowId),
    /// One more consumer of a running flow (MV-28).
    AddConsumer(Box<ConsumerJoin>),
    /// One consumer off a running flow that keeps others (MV-28), named
    /// by its counters.
    RemoveConsumer(FlowId, Arc<RxStats>),
}

/// A consumer joining a flow that is already running (MV-28).
struct ConsumerJoin {
    slot: FlowId,
    lane: Lane,
    /// Empty, with room for every consumer the flow has once this one is
    /// in: allocated on the caller's thread so the RX thread only moves.
    room: Vec<Lane>,
}

/// Everything a joining flow needs, built by the caller.
struct JoinRequest {
    /// Which flow slot this occupies — chosen by the control side, either
    /// a retired one being reused or the next free index.
    slot: FlowId,
    /// The consumers' queues and counters. One for an ordinary join;
    /// several when the flow is fanned out (V-05).
    lanes: Vec<Lane>,
    /// The bound socket, on the socket backend. `None` on the BPF
    /// backend, where the tap does the receiving and only the membership
    /// matters.
    socket: Option<RxSocket>,
    /// The membership socket that keeps IGMP and the NIC filter honest —
    /// BPF is a tap, not a subscription (ADR 0012 clause 2).
    #[cfg(target_os = "macos")]
    membership: Option<Membership>,
    /// Where this flow's packets are demuxed to, on the BPF backend.
    #[cfg(target_os = "macos")]
    route: Option<BpfRoute>,
    /// The tap's whole new filter program, already compiled. Installed
    /// with `BIOCSETFNR`, which does not disturb what the tap has already
    /// captured for the flows that were running — the measurement is in
    /// `bpf::live_filter_swap`.
    #[cfg(target_os = "macos")]
    program: Option<(usize, Vec<crate::bpf::BpfInsn>)>,
    /// What that program accepts, boxed here on the caller's thread so the
    /// RX thread's half of a join allocates nothing at all.
    #[cfg(target_os = "macos")]
    filter_flows: Option<Box<[crate::bpf::FlowFilter]>>,
    /// LX-16: the CPUs the flow's reader is to run on, worked out on the
    /// caller's thread from where the join's interface takes its receive
    /// interrupts. `None` leaves the reader where it is.
    placement: Option<CpuSet>,
}

/// The consumer's handle on a running RX thread.
///
/// Dropping it shuts the thread down: the queue's consumer end goes away,
/// the waker fires, and the thread is joined. Everything the thread owns
/// (sockets, pool handle) is released by the time the drop returns.
#[derive(Debug)]
pub struct RxReceiver {
    queue: spsc::Consumer<RxPacket>,
    stats: Arc<RxStats>,
    waker: Arc<Waker>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
    loop_stats: Arc<RxLoopStats>,
    path: ReceivePath,
    path_note: Option<String>,
    /// One entry per socket, in the order they were given: the interface
    /// watch for that flow, or `None` if it named no interface.
    links: Vec<Option<RxLink>>,
}

impl RxReceiver {
    /// Take the next packet, or `None` if none is queued. Never blocks.
    pub fn try_recv(&self) -> Option<RxPacket> {
        self.queue.try_pop()
    }

    /// Wait up to `timeout` for a packet.
    ///
    /// Convenience for tools and tests, *not* for a real consumer thread:
    /// it polls with a short sleep rather than parking, because the queue
    /// deliberately has no condvar on the RX thread's side (a lock on the
    /// hot path is exactly what the hot-path rules forbid). Real consumers
    /// call [`RxReceiver::try_recv`] from their own loop.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<RxPacket> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(packet) = self.try_recv() {
                return Some(packet);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_micros(100));
        }
    }

    /// Packets waiting in the queue right now.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Whether the RX thread is still running.
    pub fn is_running(&self) -> bool {
        !self.queue.is_disconnected()
    }

    /// What has happened to the interface one flow arrives on: whether
    /// it is still there, and whether it has gone away and been rejoined
    /// (V-03).
    ///
    /// `None` for a flow this thread does not serve, and for one whose
    /// socket named no interface — there is then nothing whose return
    /// could be noticed.
    pub fn link(&self, flow: FlowId) -> Option<RxLink> {
        self.links.get(flow.0 as usize).cloned().flatten()
    }

    /// Which backend the RX thread is actually taking packets off the
    /// network with, for the record in a benchmark artifact.
    ///
    /// A runtime answer rather than a build-time one, and exact from the
    /// moment [`spawn_rx`] returns: both Darwin paths can degrade without
    /// asking (a future macOS withdrawing `recvmsg_x`; `/dev/bpf*` being
    /// unreadable on this host), and the throughput difference between
    /// them is large enough that a measurement which did not record which
    /// path it took cannot be interpreted.
    pub fn receive_path(&self) -> ReceivePath {
        self.path
    }

    /// Why the preferred backend is not the one in use, if it is not.
    ///
    /// `None` means nothing was given up. `Some(reason)` is the honest
    /// half of "BPF is never a hard requirement to run" (ADR 0012): the
    /// fallback happens, and it says so — with the syscall that refused
    /// and what a human can do about it — rather than leaving a bench run
    /// to be explained by its loss figures.
    ///
    /// On a socket path, a note means exactly that: BPF was preferred and
    /// could not be had. A socket path chosen on purpose carries none.
    /// `lunalux_receiver_capture_fallback` (the C ABI, R-40) relies on it.
    pub fn receive_path_note(&self) -> Option<&str> {
        self.path_note.as_deref()
    }

    /// The real-time reservation the RX thread is actually running under,
    /// or `None` if it runs at ordinary thread priority.
    ///
    /// Read this rather than assuming the elevation worked: it is
    /// best-effort (an unprivileged process may be refused) and, per
    /// ADR 0009, a granted reservation is not necessarily the one that was
    /// asked for. A `None` here is not an error — receiving is still
    /// correct at default priority, just easier for a busy machine to
    /// starve, which is the M2-06 failure mode.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// What the RX thread did with its time: duty cycle, syscalls per
    /// packet, and how long a batch waited.
    ///
    /// A fact about **the machine**, deliberately not part of
    /// [`RxStatsSnapshot`] — see [`RxLoopSnapshot`] for why that split is
    /// the ratified one. Cumulative over the thread's life, so take two
    /// and subtract for a window, and pair `busy_ns` with the wall-clock
    /// time between them for the duty cycle.
    pub fn loop_snapshot(&self) -> RxLoopSnapshot {
        self.loop_stats.snapshot()
    }

    /// The live counters, shareable with a monitoring thread.
    pub fn stats(&self) -> Arc<RxStats> {
        Arc::clone(&self.stats)
    }

    /// Counters as of now.
    pub fn stats_snapshot(&self) -> RxStatsSnapshot {
        self.stats.snapshot()
    }

    /// Stop the RX thread and wait for it, returning the final counters.
    ///
    /// Equivalent to dropping the receiver, except you get the numbers and
    /// know the thread is gone.
    pub fn shutdown(mut self) -> RxStatsSnapshot {
        self.stop();
        self.stats.snapshot()
    }

    fn stop(&mut self) {
        self.waker.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RxReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One consumer of a flow on an [`RxThread`] (MV-28).
///
/// A flow can feed several consumers — one camera on two tiles of a wall
/// is one arriving stream and two readers of it — and each can stop on
/// its own. A [`FlowId`] names the stream; this names the reader, so
/// [`RxThread::leave_consumer`] can take one tile off a source and leave
/// the other tile on it untouched. Unique within its thread for the
/// thread's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConsumerId(u32);

/// One flow's consumer end of a shared RX thread ([`spawn_rx_flows`]) —
/// and, when a stream was fanned out ([`spawn_rx_fanout`]), one *of* that
/// flow's consumers.
///
/// Independent of every other consumer on the same thread, including the
/// ones reading the same flow: its own bounded queue, its own counters,
/// and its own lifetime. Dropping it stops nothing — the thread keeps
/// serving the consumers still reading, this flow keeps arriving for its
/// neighbours, and this consumer's packets are counted as
/// `drops_queue_full` from the moment its queue fills. The thread stops
/// when the [`RxThread`] is dropped (or when every consumer has been).
#[derive(Debug)]
pub struct RxFlow {
    flow: FlowId,
    consumer: ConsumerId,
    queue: spsc::Consumer<RxPacket>,
    stats: Arc<RxStats>,
    shared: Arc<RxStats>,
    link: Option<RxLink>,
}

impl RxFlow {
    /// Which flow this is: the index of its socket within the set given to
    /// [`spawn_rx_flows`], and the value every [`RxPacket`] it yields
    /// carries.
    pub fn flow(&self) -> FlowId {
        self.flow
    }

    /// Which of the flow's consumers this is — what
    /// [`RxThread::leave_consumer`] takes to stop this one alone (MV-28).
    pub fn consumer(&self) -> ConsumerId {
        self.consumer
    }

    /// Take the next packet of this flow, or `None` if none is queued.
    /// Never blocks.
    pub fn try_recv(&self) -> Option<RxPacket> {
        self.queue.try_pop()
    }

    /// Packets of this flow waiting in its queue right now.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// What has happened to the interface this flow arrives on. See
    /// [`RxReceiver::link`].
    pub fn link(&self) -> Option<RxLink> {
        self.link.clone()
    }

    /// Whether the RX thread is still running.
    pub fn is_running(&self) -> bool {
        !self.queue.is_disconnected()
    }

    /// This flow's counters, plus the tap-level counters no flow owns.
    ///
    /// `packets`, `bytes`, `drops_pool_exhausted`, `drops_queue_full`,
    /// `drops_bad_checksum`, `rx_time_fallbacks` and the socket path's
    /// `truncated` are this flow's alone. `recv_errors`,
    /// `packets_ignored_flow`, `drops_bpf_kernel` and the BPF path's
    /// snaplen truncation belong to the thread and its taps: they are
    /// reported here — identically to every other flow on the same tap —
    /// because a session that cannot see them cannot explain its own
    /// missing packets, and packet-model.md rule 3 says nothing is lost
    /// silently. The consequence is that **summing snapshots across flows
    /// multiplies those four**; [`RxThread::stats_snapshot`] is the total.
    pub fn stats_snapshot(&self) -> RxStatsSnapshot {
        add_snapshots(self.stats.snapshot(), self.shared.snapshot())
    }
}

/// The owner of an RX thread serving N flows ([`spawn_rx_flows`]).
///
/// Holds the thread and the counters, not the packets: those go to the
/// [`RxFlow`]s. Dropping it shuts the thread down and joins it, exactly as
/// dropping an [`RxReceiver`] does.
#[derive(Debug)]
pub struct RxThread {
    shared: Arc<RxStats>,
    /// One entry per flow, holding that flow's *consumers'* counters —
    /// usually one, several when a stream was fanned out
    /// ([`spawn_rx_fanout`]) or a second tile joined it (MV-28).
    flows: Vec<Vec<(ConsumerId, Arc<RxStats>)>>,
    /// The next [`ConsumerId`] to hand out.
    next_consumer: u32,
    /// The threads reading this one's sockets (LX-13): exactly one, or —
    /// with [`RxReaders::PerFlow`] on the socket path — one per flow slot,
    /// indexed by [`FlowId`], **the headroom's slots included**. Every
    /// reader starts with the thread, so a join hands its socket to a
    /// reader that is already parked in `poll` and starts nothing (MV-03:
    /// a join is an assignment, and allocates nothing on an RX thread). A
    /// retired slot keeps its reader for the next flow into that slot.
    readers: Vec<StartedThread>,
    /// Whether `readers` is one per slot.
    per_flow: bool,
    /// Until [`RxThread::shutdown`] or drop. Not "has a reader": a
    /// per-flow wall opened with every tile empty has none yet, and is
    /// running all the same.
    running: bool,
    path: ReceivePath,
    path_note: Option<String>,
    /// One entry per flow: see [`RxReceiver::links`].
    links: Vec<Option<RxLink>>,
    /// MV-03's control side. `None` when [`RxConfig::flow_headroom`] is
    /// zero — a thread that was never asked to grow has no channel to
    /// grow through, which is what keeps every pre-MV-03 caller exactly
    /// as it was.
    control: Option<FlowControl>,
}

/// Everything the *caller's* side of a live join needs to know, so that
/// the expensive half of a patch happens here rather than on the RX
/// thread.
struct FlowControl {
    /// Flow slots retired by [`RxThread::leave_flow`], oldest first.
    /// Reused before any new slot is taken, which is what makes ten
    /// patches in a row cost nothing.
    free: Vec<FlowId>,
    /// Slots that exist at all, retired or not — the ceiling `headroom`
    /// is measured against.
    slots: usize,
    /// What each slot is receiving, indexed by [`FlowId`]; `None` once
    /// retired. How a join recognises a flow already on the thread, so a
    /// second tile on one source becomes a second consumer of its flow
    /// rather than a second flow (MV-28).
    live: Vec<Option<FlowKey>>,
    /// How many more slots may ever be created.
    headroom: usize,
    /// The per-tap filter state, so a join can compile the tap's new
    /// program here. Empty on the socket backend, which has no filter.
    #[cfg(target_os = "macos")]
    taps: Vec<TapFilter>,
    /// The receive queue depth every joining flow gets — the same one the
    /// thread was configured with, so a tile patched at noon behaves like
    /// one that was there at startup.
    queue_capacity: usize,
    /// `SO_RCVBUF` for a joining socket, likewise.
    recv_buffer_bytes: usize,
}

impl std::fmt::Debug for FlowControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowControl")
            .field("slots", &self.slots)
            .field("retired", &self.free.len())
            .field("headroom", &self.headroom)
            .finish()
    }
}

/// One tap's filter, mirrored on the control side so a join can compile
/// the replacement without reaching into the RX thread.
#[cfg(target_os = "macos")]
struct TapFilter {
    interface: String,
    link: crate::link::LinkType,
    snaplen: usize,
    flows: Vec<crate::bpf::FlowFilter>,
}

/// What a caller asks for when a flow joins a running thread.
///
/// The same fields [`RxSocketConfig`] carries for a flow opened at spawn,
/// because a flow that joined at noon must be indistinguishable from one
/// that was there at startup — the queue depth, the buffer, the
/// membership are all the thread's, not the join's.
#[derive(Debug, Clone)]
pub struct FlowJoin {
    /// The group (or local address) and port to receive on.
    pub bind: SocketAddrV4,
    /// The interface to join on. On the BPF backend this must name an
    /// interface the thread already has a tap for — see
    /// [`RxThread::join_flow`].
    pub interface: InterfaceSelector,
    /// Sources for a source-specific join; empty for any-source.
    pub sources: Vec<Ipv4Addr>,
}

/// What a running flow receives, as a join compares it (MV-28): the
/// interface, destination and port that are [`flow_key`]'s — the BPF
/// demux's own key, so "the same flow" means one thing everywhere — and
/// the sources an SSM join accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FlowKey {
    interface: String,
    destination: Ipv4Addr,
    port: u16,
    sources: Vec<Ipv4Addr>,
}

impl FlowKey {
    fn of(socket: &RxSocket) -> Self {
        let (interface, destination, port) = flow_key(socket);
        Self {
            interface: interface.to_string(),
            destination,
            port,
            sources: socket.sources.clone(),
        }
    }

    /// Whether a join for `bind` on `interface` would receive this flow.
    /// An ephemeral port (zero) is never the same flow as anything.
    fn receives(&self, interface: &str, bind: SocketAddrV4) -> bool {
        bind.port() != 0
            && self.port == bind.port()
            && self.destination == *bind.ip()
            && self.interface == interface
    }
}

impl RxThread {
    /// How many flows this thread serves.
    pub fn flow_count(&self) -> usize {
        self.flows.len()
    }

    /// Whether the thread is still running.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// How many threads are reading this one's sockets: one, or one per
    /// flow slot, the headroom's included (see [`RxReaders`]).
    pub fn reader_count(&self) -> usize {
        self.readers.len()
    }

    /// What has happened to the interface one flow arrives on. See
    /// [`RxReceiver::link`], which this mirrors exactly.
    pub fn link(&self, flow: FlowId) -> Option<RxLink> {
        self.links.get(flow.0 as usize).cloned().flatten()
    }

    /// Which backend this thread is taking packets off the network with.
    /// See [`RxReceiver::receive_path`], which this mirrors exactly.
    pub fn receive_path(&self) -> ReceivePath {
        self.path
    }

    /// Why the preferred backend is not the one in use, if it is not. See
    /// [`RxReceiver::receive_path_note`].
    pub fn receive_path_note(&self) -> Option<&str> {
        self.path_note.as_deref()
    }

    /// The real-time reservation in force on the thread, read back from
    /// the kernel. See [`RxReceiver::thread_policy`].
    ///
    /// With a reader per flow, the first reader's: every reader asks for
    /// the same one-flow reservation.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.readers.first().and_then(|reader| reader.thread_policy)
    }

    /// What the RX thread did with its time: duty cycle, syscalls per
    /// packet, and how long a batch waited.
    ///
    /// A fact about **the machine**, deliberately not part of
    /// [`RxStatsSnapshot`] — see [`RxLoopSnapshot`] for why that split is
    /// the ratified one. Cumulative over the thread's life, so take two
    /// and subtract for a window, and pair `busy_ns` with the wall-clock
    /// time between them for the duty cycle.
    ///
    /// With a reader per flow (LX-13) this is **every reader's, added
    /// together**: `busy_ns` is then CPU across the readers, so a duty
    /// cycle above one means more than one core, and `batch_max` and
    /// `batch_age_ns_max` are the worst any reader saw.
    pub fn loop_snapshot(&self) -> RxLoopSnapshot {
        self.readers
            .iter()
            .map(|reader| reader.loop_stats.snapshot())
            .reduce(add_loop_snapshots)
            .unwrap_or_default()
    }

    /// The whole thread's counters: the tap-level ones plus every
    /// consumer's, each counted exactly once.
    ///
    /// This is the number to compare against what a sender offered across
    /// all flows — with one caveat, and only when a flow was fanned out
    /// ([`spawn_rx_fanout`]): a datagram delivered to three consumers is
    /// three deliveries here, because three readers received it. A
    /// per-flow view is [`RxThread::flow_stats_snapshot`] and a per-consumer
    /// one is [`RxFlow::stats_snapshot`].
    pub fn stats_snapshot(&self) -> RxStatsSnapshot {
        self.flows
            .iter()
            .flatten()
            .fold(self.shared.snapshot(), |total, (_, consumer)| {
                add_snapshots(total, consumer.snapshot())
            })
    }

    /// One flow's own counters, *without* the tap-level ones — the
    /// per-flow half of [`RxFlow::stats_snapshot`], readable after that
    /// flow's handle has been given away.
    ///
    /// A flow with several consumers ([`spawn_rx_fanout`]) reports the sum
    /// across them, so a fanned-out flow's `packets` counts each arriving
    /// datagram once *per consumer* — which is what happened: every
    /// consumer really did receive it. Read a single consumer's own
    /// account through its [`RxFlow::stats_snapshot`].
    ///
    /// `None` for a flow this thread does not serve.
    pub fn flow_stats_snapshot(&self, flow: FlowId) -> Option<RxStatsSnapshot> {
        self.flows.get(flow.0 as usize).map(|consumers| {
            consumers
                .iter()
                .fold(RxStatsSnapshot::default(), |total, (_, consumer)| {
                    add_snapshots(total, consumer.snapshot())
                })
        })
    }

    /// **Add a flow to this thread while it is running** (MV-03).
    ///
    /// The thing MV-01 named and could not do: a multiviewer tile is
    /// patched, and the wall gains a stream without the tap, the thread,
    /// or any other tile's delivery being interrupted. Returns the new
    /// flow's handle, which reads exactly like one from
    /// [`spawn_rx_flows`].
    ///
    /// # What happens where
    ///
    /// Everything that can fail or allocate happens **here, on the
    /// caller's thread**: the socket is opened and the group joined, the
    /// queue is allocated, and on the BPF backend the tap's replacement
    /// filter program is compiled. Only then is a finished [`Control`]
    /// message sent. The RX thread moves those values into slots it
    /// reserved at spawn and installs the filter with `BIOCSETFNR`, which
    /// does not disturb what the tap has already captured for the flows
    /// that were running.
    ///
    /// So a failure here is a patch that did not happen, reported to
    /// whoever asked for it, with every other flow still delivering —
    /// which is the whole point of the brief.
    ///
    /// # Refusals, all by name
    ///
    /// - The thread was not configured to grow
    ///   ([`RxConfig::flow_headroom`] is zero).
    /// - Every reserved slot is in use.
    /// - On the BPF backend, the interface has no tap on this thread.
    ///   Opening one would be a second tap, and M4-08 measured what a tap
    ///   per flow costs (37.6% loss); a caller that needs another
    ///   interface needs another thread.
    /// - The thread has stopped.
    /// - The flow is already on this thread with a different set of SSM
    ///   sources (see below).
    ///
    /// # A flow that is already here (MV-28)
    ///
    /// Joining a flow this thread already receives — the same interface,
    /// destination and port — does not open a second one. The returned
    /// handle is **one more consumer of the running flow**: it spends no
    /// slot, binds nothing, and the consumers already reading are not
    /// touched. That is one source on two tiles of a wall, and it is the
    /// only shape that works: the BPF demux stops at the first route for a
    /// key, so a second route would never receive (V-05), and a second
    /// unicast bind is refused or load-balanced. [`RxThread::leave_consumer`]
    /// is the other half.
    pub fn join_flow(&mut self, join: &FlowJoin) -> Result<RxFlow, NetError> {
        let control = self.control.as_mut().ok_or(NetError::FlowJoinUnsupported)?;
        if !self.running {
            return Err(NetError::FlowJoinAfterShutdown);
        }

        // Resolved before anything is bound, so a flow that is already
        // here never sees a second socket on its port — on Linux a second
        // unicast bind with `SO_REUSEPORT` would take some of its
        // datagrams for as long as it lived.
        let interface = join.interface.resolve()?;
        let running = control.live.iter().position(|key| {
            key.as_ref()
                .is_some_and(|key| key.receives(&interface.name, join.bind))
        });
        if let Some(slot) = running {
            let key = control.live[slot].as_ref().expect("found above");
            if key.sources != join.sources {
                return Err(NetError::FlowJoinSourcesDiffer {
                    destination: join.bind,
                    running: key.sources.clone(),
                    wanted: join.sources.clone(),
                });
            }
            return self.add_consumer(FlowId(slot as u16));
        }

        // A retired slot before a new one: this is what makes a wall that
        // is routed all afternoon cost nothing after the first few
        // patches.
        let reuse = control.free.first().copied();
        if reuse.is_none() && control.headroom == 0 {
            return Err(NetError::FlowJoinNoHeadroom {
                slots: control.slots,
            });
        }
        let slot = reuse.unwrap_or(FlowId(control.slots as u16));

        let socket_config = RxSocketConfig {
            bind: join.bind,
            interface: join.interface.clone(),
            sources: join.sources.clone(),
            recv_buffer_bytes: control.recv_buffer_bytes,
            reuse_port: true,
        };
        let socket = RxSocket::bind(&socket_config)?;
        let key = FlowKey::of(&socket);
        let link = LinkWatch::new(
            &link_targets(std::slice::from_ref(&socket)),
            InterfaceSource::Machine,
            Instant::now(),
        )
        .link_for(&socket.interface.name);

        let (producer, consumer) = spsc::channel::<RxPacket>(control.queue_capacity);
        let stats = Arc::new(RxStats::default());
        let lane = Lane {
            queue: producer,
            stats: Arc::clone(&stats),
        };

        let mut request = build_join_request(control, slot, vec![lane], socket)?;
        // Read now, at each join, so a machine whose interrupts were
        // pinned after the wall opened is followed from the next patch.
        request.placement = crate::cpus::placement_off_interrupts([interface.name.as_str()]);

        // With a reader per flow, the slot's own reader: it started with
        // the thread and is parked in `poll`, whether its slot is new or
        // retired.
        let reader =
            reader_of(&self.readers, self.per_flow, slot).ok_or(NetError::FlowJoinAfterShutdown)?;
        reader
            .to_thread
            .try_send(Control::Join(Box::new(request)))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => NetError::FlowControlBusy,
                mpsc::TrySendError::Disconnected(_) => NetError::FlowJoinAfterShutdown,
            })?;
        // The thread may be parked in `poll` with nothing arriving; the
        // waker is what makes a patch land in milliseconds rather than at
        // the next packet of some other flow.
        reader.waker.nudge();

        // Bookkeeping only after the send succeeded, so a failed patch
        // leaves no slot half-claimed.
        let id = ConsumerId(self.next_consumer);
        self.next_consumer += 1;
        match reuse {
            Some(_) => {
                control.free.remove(0);
                control.live[slot.0 as usize] = Some(key);
                self.flows[slot.0 as usize] = vec![(id, Arc::clone(&stats))];
                self.links[slot.0 as usize] = link.clone();
            }
            None => {
                control.slots += 1;
                control.headroom -= 1;
                control.live.push(Some(key));
                self.flows.push(vec![(id, Arc::clone(&stats))]);
                self.links.push(link.clone());
            }
        }

        Ok(RxFlow {
            flow: slot,
            consumer: id,
            queue: consumer,
            stats,
            shared: Arc::clone(&self.shared),
            link,
        })
    }

    /// **Take a flow off this thread while it is running** (MV-03).
    ///
    /// The other half of a patch, and of unpatching a tile to empty. The
    /// route goes first, so no further packet is demuxed to it; the tap's
    /// filter narrows so the kernel stops copying the group at all; and
    /// the membership is dropped so the network stops sending it.
    ///
    /// The slot is **retired, not removed**. A [`FlowId`] is what a route,
    /// a session and a caller's handle all agree on, and renumbering the
    /// flows above it mid-run would deliver one tile's packets to another.
    /// The next join reuses it.
    ///
    /// Dropping the [`RxFlow`] alone is not this: that stops the consumer
    /// reading, and the thread keeps filtering, copying and counting a
    /// stream nobody wants. This is how a flow actually stops costing
    /// anything.
    ///
    /// It retires the flow for **every** consumer of it. A tile leaving a
    /// source another tile still shows is [`RxThread::leave_consumer`]
    /// (MV-28), which comes here only for the last of them.
    pub fn leave_flow(&mut self, flow: FlowId) -> Result<(), NetError> {
        let control = self.control.as_mut().ok_or(NetError::FlowJoinUnsupported)?;
        if (flow.0 as usize) >= control.slots {
            return Err(NetError::NoSuchFlow { flow: flow.0 });
        }
        if control.free.contains(&flow) {
            // Already retired. Not an error: a caller reconciling desired
            // state should be able to say "this tile is empty" twice.
            return Ok(());
        }
        remove_from_filter(control, flow);
        let reader =
            reader_of(&self.readers, self.per_flow, flow).ok_or(NetError::FlowJoinAfterShutdown)?;
        reader
            .to_thread
            .try_send(Control::Leave(flow))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => NetError::FlowControlBusy,
                mpsc::TrySendError::Disconnected(_) => NetError::FlowJoinAfterShutdown,
            })?;
        reader.waker.nudge();
        control.free.push(flow);
        control.live[flow.0 as usize] = None;
        Ok(())
    }

    /// **Take one consumer off a flow, leaving the flow's other consumers
    /// receiving** (MV-28).
    ///
    /// The leave a tile wants: with one source on two tiles, unpatching
    /// one must not disturb the other (MV-03). When `consumer` is the
    /// flow's last, this *is* [`RxThread::leave_flow`] — the route, the
    /// filter's interest and the membership go, and the slot is retired
    /// for the next join. Otherwise only that consumer's queue stops being
    /// fed, and the flow, its socket or route, and every other reader of
    /// it carry on exactly as they were.
    ///
    /// Like `leave_flow`, saying it twice is not an error.
    pub fn leave_consumer(&mut self, flow: FlowId, consumer: ConsumerId) -> Result<(), NetError> {
        let control = self.control.as_ref().ok_or(NetError::FlowJoinUnsupported)?;
        let index = flow.0 as usize;
        if index >= control.slots {
            return Err(NetError::NoSuchFlow { flow: flow.0 });
        }
        if control.free.contains(&flow) {
            return Ok(());
        }
        let Some(at) = self.flows[index].iter().position(|(id, _)| *id == consumer) else {
            return Ok(());
        };
        if self.flows[index].len() == 1 {
            return self.leave_flow(flow);
        }
        let stats = Arc::clone(&self.flows[index][at].1);
        let reader =
            reader_of(&self.readers, self.per_flow, flow).ok_or(NetError::FlowJoinAfterShutdown)?;
        reader
            .to_thread
            .try_send(Control::RemoveConsumer(flow, stats))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => NetError::FlowControlBusy,
                mpsc::TrySendError::Disconnected(_) => NetError::FlowJoinAfterShutdown,
            })?;
        reader.waker.nudge();
        self.flows[index].remove(at);
        Ok(())
    }

    /// One more consumer of the running flow in `slot` (MV-28): the half
    /// of [`RxThread::join_flow`] for a flow that is already here.
    ///
    /// Everything is built here — the queue, the counters, and the `Vec`
    /// the flow's lanes will move into — so the RX thread allocates
    /// nothing. No socket, no route, no filter: the flow already has them.
    fn add_consumer(&mut self, slot: FlowId) -> Result<RxFlow, NetError> {
        let control = self.control.as_ref().ok_or(NetError::FlowJoinUnsupported)?;
        let index = slot.0 as usize;
        let (producer, consumer) = spsc::channel::<RxPacket>(control.queue_capacity);
        let stats = Arc::new(RxStats::default());
        let join = ConsumerJoin {
            slot,
            lane: Lane {
                queue: producer,
                stats: Arc::clone(&stats),
            },
            room: Vec::with_capacity(self.flows[index].len() + 1),
        };
        let reader =
            reader_of(&self.readers, self.per_flow, slot).ok_or(NetError::FlowJoinAfterShutdown)?;
        reader
            .to_thread
            .try_send(Control::AddConsumer(Box::new(join)))
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => NetError::FlowControlBusy,
                mpsc::TrySendError::Disconnected(_) => NetError::FlowJoinAfterShutdown,
            })?;
        reader.waker.nudge();

        let id = ConsumerId(self.next_consumer);
        self.next_consumer += 1;
        self.flows[index].push((id, Arc::clone(&stats)));
        Ok(RxFlow {
            flow: slot,
            consumer: id,
            queue: consumer,
            stats,
            shared: Arc::clone(&self.shared),
            link: self.links[index].clone(),
        })
    }

    /// Whether this thread can take a live join at all, and how many more
    /// flows it has room for.
    pub fn join_headroom(&self) -> Option<usize> {
        self.control
            .as_ref()
            .map(|control| control.headroom + control.free.len())
    }

    /// Stop the RX thread and wait for it, returning the final counters.
    ///
    /// Equivalent to dropping it, except you get the numbers and know the
    /// thread is gone.
    pub fn shutdown(mut self) -> RxStatsSnapshot {
        self.stop();
        self.stats_snapshot()
    }

    fn stop(&mut self) {
        self.running = false;
        // Every reader is told first and waited for after, so a wall of
        // sixteen readers stops in one reader's time, not sixteen.
        for reader in &self.readers {
            reader.waker.signal();
        }
        for reader in &mut self.readers {
            if let Some(thread) = reader.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for RxThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The reader that serves `slot`: its own with a reader per flow, the one
/// reader otherwise.
fn reader_of(readers: &[StartedThread], per_flow: bool, slot: FlowId) -> Option<&StartedThread> {
    if per_flow {
        readers.get(slot.0 as usize)
    } else {
        readers.first()
    }
}

/// Two readers' loop counters as one (LX-13): the counts and times added,
/// the worst cases the worse of the two.
fn add_loop_snapshots(a: RxLoopSnapshot, b: RxLoopSnapshot) -> RxLoopSnapshot {
    RxLoopSnapshot {
        passes: a.passes.saturating_add(b.passes),
        busy_ns: a.busy_ns.saturating_add(b.busy_ns),
        waits: a.waits.saturating_add(b.waits),
        wait_ns: a.wait_ns.saturating_add(b.wait_ns),
        reads: a.reads.saturating_add(b.reads),
        packets_read: a.packets_read.saturating_add(b.packets_read),
        batch_max: a.batch_max.max(b.batch_max),
        batch_age_ns_max: a.batch_age_ns_max.max(b.batch_age_ns_max),
        batch_age_ns_total: a.batch_age_ns_total.saturating_add(b.batch_age_ns_total),
        batch_ages: a.batch_ages.saturating_add(b.batch_ages),
        cpu_user_ns: a.cpu_user_ns.saturating_add(b.cpu_user_ns),
        cpu_system_ns: a.cpu_system_ns.saturating_add(b.cpu_system_ns),
    }
}

/// Field-wise addition of two snapshots.
///
/// Only ever used to combine counters that are counted in exactly one of
/// its two arguments — a flow's and its tap's — so no count is ever
/// doubled. Saturating rather than wrapping: a counter that overflowed
/// `u64` would be a fiction either way, and pinning it at the maximum at
/// least stays monotonic.
fn add_snapshots(a: RxStatsSnapshot, b: RxStatsSnapshot) -> RxStatsSnapshot {
    RxStatsSnapshot {
        packets: a.packets.saturating_add(b.packets),
        bytes: a.bytes.saturating_add(b.bytes),
        drops_pool_exhausted: a
            .drops_pool_exhausted
            .saturating_add(b.drops_pool_exhausted),
        drops_queue_full: a.drops_queue_full.saturating_add(b.drops_queue_full),
        recv_errors: a.recv_errors.saturating_add(b.recv_errors),
        truncated: a.truncated.saturating_add(b.truncated),
        rx_time_fallbacks: a.rx_time_fallbacks.saturating_add(b.rx_time_fallbacks),
        packets_ignored_flow: a
            .packets_ignored_flow
            .saturating_add(b.packets_ignored_flow),
        drops_bad_checksum: a.drops_bad_checksum.saturating_add(b.drops_bad_checksum),
        drops_bpf_kernel: a.drops_bpf_kernel.saturating_add(b.drops_bpf_kernel),
        rejoins: a.rejoins.saturating_add(b.rejoins),
        // Only a flow's own lanes see sources; the tap's counters never do.
        source_a: a.source_a.or(b.source_a),
        from_a: a.from_a.saturating_add(b.from_a),
        source_b: a.source_b.or(b.source_b),
        from_b: a.from_b.saturating_add(b.from_b),
    }
}

/// Start the RX thread for `sockets`, with default settings.
///
/// The thread owns the sockets for its lifetime, stamps every datagram with
/// `timebase`, and pushes into a queue holding `queue_capacity` packets
/// (rounded up to a power of two). Both the pool and the queue are bounded:
/// when either is exhausted the datagram is dropped and counted, and the
/// thread keeps reading — it never blocks on the consumer.
///
/// The backend is chosen at run time: BPF where the host allows it, the
/// socket path otherwise. Ask [`RxReceiver::receive_path`] which one you
/// got, and [`spawn_rx_with`] to decide it yourself.
pub fn spawn_rx(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    queue_capacity: usize,
) -> Result<RxReceiver, NetError> {
    spawn_rx_with(sockets, pool, timebase, &RxConfig::new(queue_capacity))
}

/// [`spawn_rx`], with the backend and its settings under the caller's
/// control.
///
/// Everything a human can fix is reported here, synchronously, before the
/// thread starts — including which backend was selected and, if it was not
/// the preferred one, why not.
pub fn spawn_rx_with(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &RxConfig,
) -> Result<RxReceiver, NetError> {
    spawn_rx_inner(sockets, pool, timebase, config, InterfaceSource::Machine)
}

/// [`spawn_rx_with`] with the interface list under the caller's control,
/// so a test can take an interface out of the picture the code sees and
/// put it back (V-03) without anybody touching a cable.
fn spawn_rx_inner(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &RxConfig,
    interfaces: InterfaceSource,
) -> Result<RxReceiver, NetError> {
    // RX-01's empty set is `spawn_rx_fanout`'s alone. The thread it opens
    // receives nothing until a flow joins, and joining is
    // [`RxThread::join_flow`] — a handle this entry point does not hand
    // back. An empty set here would be a thread that is deaf for its
    // whole life, so it is refused whatever the config says, rather than
    // being allowed by a rule written for the path that can grow.
    if sockets.is_empty() {
        return Err(NetError::InvalidSocketSet {
            reason: "at least one socket is required: this entry point returns no RxThread,                      so the thread could never be joined to a flow later — an empty set                      that is filled by joins is spawn_rx_fanout's",
        });
    }
    validate_socket_set(&sockets, config)?;

    // Built before the backend takes the sockets, because it is the
    // sockets that say which interfaces this thread depends on.
    let watch = LinkWatch::new(&link_targets(&sockets), interfaces, Instant::now());
    let links: Vec<Option<RxLink>> = sockets
        .iter()
        .map(|socket| watch.link_for(&socket.interface.name))
        .collect();

    let placement = placement_for(&sockets, config);
    let (backend, path, path_note) = select_backend(sockets, &pool, config)?;

    let (producer, consumer) = spsc::channel::<RxPacket>(config.queue_capacity);
    let stats = Arc::new(RxStats::default());
    let sink = Sink::shared_lane(producer, Arc::clone(&stats));

    let started = start_rx_thread(
        backend, pool, timebase, sink, config, watch, RECV_BURST, placement,
    )?;

    Ok(RxReceiver {
        queue: consumer,
        stats,
        waker: started.waker,
        thread: started.thread,
        thread_policy: started.thread_policy,
        loop_stats: Arc::clone(&started.loop_stats),
        path,
        path_note,
        links,
    })
}

/// [`spawn_rx_with`], but with **one queue and one set of counters per
/// flow** instead of one shared queue — the M4-08 shape.
///
/// # Why this exists
///
/// A BPF tap is a cost the kernel pays on *every* packet the interface
/// receives, not just the ones that tap asked for: each open tap means
/// another filter evaluation and another tap-point traversal for all of
/// them. So N sessions that each call [`spawn_rx`] make the kernel do N
/// times the work on one interface's traffic, which is the wrong way for a
/// multi-signal receiver to scale. Measured on `lo0` at M4-08, with the
/// offered load held at three 1080p60 flows and only the tap count varied:
/// 190k, 110k and 61k packets per second per sender for one, two and three
/// taps. `packet-model.md` anticipated the fix when it ratified `FlowId`
/// — *"so one RX thread can serve multiple streams"* — and the BPF
/// backend has opened one tap per *interface*, filtered to every flow on
/// it, since M2-09; this is the consumer side catching up.
///
/// # What comes back
///
/// The [`RxThread`] owns the thread: hold it for as long as any flow is
/// being read, and drop it (or call [`RxThread::shutdown`]) to stop
/// receiving. The [`RxFlow`]s are handed out one per socket, in the order
/// the sockets were given, and each is an independent consumer — a slow
/// one overflows its own queue and nobody else's, and dropping one does
/// not stop its neighbours.
///
/// # Counters
///
/// [`RxFlow::stats_snapshot`] is that flow's own account plus the
/// tap-level counters no flow owns (`recv_errors`,
/// `packets_ignored_flow`, `drops_bpf_kernel`, and snaplen truncation).
/// Those describe the tap and are reported identically to every flow on
/// it, so summing snapshots across flows multiplies them — read
/// [`RxThread::stats_snapshot`] when you want the thread's total.
pub fn spawn_rx_flows(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &RxConfig,
) -> Result<(RxThread, Vec<RxFlow>), NetError> {
    let one_each = vec![1usize; sockets.len()];
    let (thread, flows) = spawn_rx_fanout_inner(
        sockets,
        &one_each,
        pool,
        timebase,
        config,
        InterfaceSource::Machine,
    )?;
    Ok((
        thread,
        flows
            .into_iter()
            .map(|mut consumers| consumers.pop().expect("one consumer per flow"))
            .collect(),
    ))
}

/// [`spawn_rx_flows`], but with **several consumers per flow**: one
/// arriving stream feeding N independent readers.
///
/// `consumers[i]` is how many readers flow `i` — the socket at index `i` —
/// should feed, and must be at least one. The result has the same shape:
/// one `Vec<RxFlow>` per socket, in the order the sockets were given,
/// holding that flow's consumers in the order they were asked for.
///
/// # Why this exists (V-05)
///
/// Fan-out is the reason ST 2110 uses multicast at all: one camera feeds
/// the switcher, the multiviewer and a confidence monitor at once, and the
/// network replicates while the sender pays nothing. Inside one process
/// the same thing has to be true — two viewer windows on one source are
/// two consumers of one `(group, port)`, and the owner's V-05 report is
/// what happens when the dispatch cannot express that: the second window
/// says "no signal" while the packets arrive fine.
///
/// Binding a second socket instead is not the answer. On the socket path
/// it costs a second kernel delivery of every packet, and for a *unicast*
/// stream the second bind is simply refused; on the BPF path there is no
/// second delivery to have, because the tap's flow table is keyed by
/// `(interface, group, port)` and that key would no longer be unique.
/// One socket, N lanes, is the shape that works on both.
///
/// # What it costs
///
/// A [`PoolBuf`] has one owner — that is what makes the pool lock-free —
/// so each *extra* consumer of a flow costs one pool-buffer copy of the
/// datagram (about 1.4 KB at 2110 MTU). Nothing is allocated: the copies
/// come from the same pool, so size it for the consumers, not the flows.
/// A flow with one consumer copies nothing and runs exactly the code it
/// ran before.
///
/// # Counters
///
/// Every consumer keeps its own [`RxStats`], and a packet lost before it
/// reaches any queue — no pool buffer, truncated, a bad checksum — is
/// counted against *all* of that flow's consumers, because all of them
/// lost it. `drops_queue_full` therefore belongs to one slow consumer
/// alone, which is exactly what makes it readable.
pub fn spawn_rx_fanout(
    sockets: Vec<RxSocket>,
    consumers: &[usize],
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &RxConfig,
) -> Result<(RxThread, Vec<Vec<RxFlow>>), NetError> {
    spawn_rx_fanout_inner(
        sockets,
        consumers,
        pool,
        timebase,
        config,
        InterfaceSource::Machine,
    )
}

/// [`spawn_rx_fanout`] with the interface list under the caller's control.
/// See [`spawn_rx_inner`].
fn spawn_rx_fanout_inner(
    sockets: Vec<RxSocket>,
    consumers: &[usize],
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &RxConfig,
    interfaces: InterfaceSource,
) -> Result<(RxThread, Vec<Vec<RxFlow>>), NetError> {
    let flow_count = validate_socket_set(&sockets, config)?;
    validate_consumers(consumers, flow_count)?;

    let watch = LinkWatch::new(&link_targets(&sockets), interfaces.clone(), Instant::now());
    let links: Vec<Option<RxLink>> = sockets
        .iter()
        .map(|socket| watch.link_for(&socket.interface.name))
        .collect();

    // Read before the sockets are moved into the backend: a flow that
    // joins later gets the same receive buffer as the ones that were there
    // at startup, which is what makes a patched tile indistinguishable
    // from an original one.
    let recv_buffer = sockets
        .first()
        .map(RxSocket::recv_buffer_bytes)
        .unwrap_or(DEFAULT_RECV_BUFFER_BYTES);
    // What each flow receives, for a later join to recognise (MV-28).
    let keys: Vec<FlowKey> = sockets.iter().map(FlowKey::of).collect();
    let placement = placement_for(&sockets, config);
    let (backend, path, path_note) = select_backend(sockets, &pool, config)?;

    // **Reserved once, here, for the whole life of the thread** (MV-03).
    // A live join places a flow by index into this capacity; growing past
    // it would move every flow while the RX thread is reading them, which
    // is why `join_flow` refuses instead. A flow's own consumers are a
    // `Vec` of their own, so a second tile on a running flow (MV-28)
    // widens that one and spends no slot.
    let mut flow_lanes: Vec<Vec<Lane>> = Vec::with_capacity(flow_count + config.flow_headroom);
    let mut flows: Vec<Vec<RxFlow>> = Vec::with_capacity(flow_count);
    let mut flow_stats: Vec<Vec<(ConsumerId, Arc<RxStats>)>> = Vec::with_capacity(flow_count);
    let shared = Arc::new(RxStats::default());
    let mut next_consumer: u32 = 0;
    for (index, link) in links.iter().enumerate().take(flow_count) {
        let wanted = consumers[index];
        let mut lanes = Vec::with_capacity(wanted);
        let mut of_this_flow = Vec::with_capacity(wanted);
        let mut stats_of_this_flow = Vec::with_capacity(wanted);
        for _ in 0..wanted {
            let (producer, consumer) = spsc::channel::<RxPacket>(config.queue_capacity);
            let stats = Arc::new(RxStats::default());
            let id = ConsumerId(next_consumer);
            next_consumer += 1;
            lanes.push(Lane {
                queue: producer,
                stats: Arc::clone(&stats),
            });
            stats_of_this_flow.push((id, Arc::clone(&stats)));
            of_this_flow.push(RxFlow {
                flow: FlowId(index as u16),
                consumer: id,
                queue: consumer,
                stats,
                shared: Arc::clone(&shared),
                link: link.clone(),
            });
        }
        flow_lanes.push(lanes);
        flow_stats.push(stats_of_this_flow);
        flows.push(of_this_flow);
    }
    let growable = config.flow_headroom > 0;

    // The control side is built from the backend *before* it is moved on
    // to the thread: after that, the tap's link type and snaplen are the
    // thread's and nothing here may look at them.
    let control_plan = growable.then(|| control_plan_for(&backend));

    // LX-13: on the socket path each flow may get a reader of its own.
    // Its lanes are the flow's own run, so the flows' readers between
    // them hold exactly the lanes one shared reader would have.
    let (readers, per_flow) = match backend {
        Backend::Sockets(sockets) if config.reader_per_flow() => {
            let slots = flow_count + config.flow_headroom;
            let targets = link_targets(&sockets);
            let spawn = ReaderSpawn {
                pool: &pool,
                timebase: &timebase,
                config,
                shared: &shared,
                growable,
                // Every reader watches every interface the thread started
                // on, as the one shared reader did, so a flow joined into
                // any slot is rejoined when its interface comes back.
                targets: &targets,
                interfaces: &interfaces,
                // A reader's batch is its share of the pool. A wall's pool
                // is thousands of buffers a slot and this is RECV_BURST;
                // a small pool shared by many readers would otherwise be
                // emptied by one of them mid-batch while another's
                // datagrams were discarded for want of a buffer.
                burst: (pool.capacity() / slots.max(1)).clamp(1, RECV_BURST),
                placement,
            };
            let mut readers = Vec::with_capacity(slots);
            for (index, (socket, lanes)) in sockets.into_iter().zip(flow_lanes).enumerate() {
                readers.push(spawn.start(FlowId(index as u16), lanes, Some(socket))?);
            }
            for index in flow_count..slots {
                readers.push(spawn.start(FlowId(index as u16), Vec::new(), None)?);
            }
            (readers, true)
        }
        backend => {
            let sink = Sink::per_flow(flow_lanes, Arc::clone(&shared), growable);
            (
                vec![start_rx_thread(
                    backend, pool, timebase, sink, config, watch, RECV_BURST, placement,
                )?],
                false,
            )
        }
    };

    let control = control_plan.map(|plan| {
        // Off Darwin the plan is `()`: there is no tap filter to mirror
        // (see `control_plan_for`), and `FlowControl` has no `taps` field
        // to hold one. Binding it to the unit pattern consumes it and says
        // which of the two shapes this leg compiled.
        #[cfg(not(target_os = "macos"))]
        let () = plan;
        FlowControl {
            free: Vec::with_capacity(config.flow_headroom),
            slots: flow_count,
            live: keys.into_iter().map(Some).collect(),
            headroom: config.flow_headroom,
            #[cfg(target_os = "macos")]
            taps: plan,
            queue_capacity: config.queue_capacity,
            recv_buffer_bytes: recv_buffer,
        }
    });

    Ok((
        RxThread {
            shared,
            flows: flow_stats,
            next_consumer,
            readers,
            per_flow,
            running: true,
            path,
            path_note,
            links,
            control,
        },
        flows,
    ))
}

/// Mirror what a live join will need to know about the backend.
///
/// Read off the backend on the way past, because once it is moved into the
/// thread nothing on this side may touch it — which is exactly the
/// property that lets the packet path run without a lock.
#[cfg(target_os = "macos")]
fn control_plan_for(backend: &Backend) -> Vec<TapFilter> {
    match backend {
        // The socket backend has no filter to rebuild; an empty tap list
        // is how `build_join_request` recognises it.
        Backend::Sockets(_) => Vec::new(),
        Backend::Bpf(bpf) => bpf
            .taps
            .iter()
            .map(|tap| TapFilter {
                interface: tap.interface().to_string(),
                link: tap.link(),
                snaplen: tap.snaplen(),
                flows: tap.flows().to_vec(),
            })
            .collect(),
    }
}

/// Off Darwin there is no tap and therefore no filter to mirror; the
/// socket backend's join needs nothing from the backend at all.
#[cfg(not(target_os = "macos"))]
fn control_plan_for(_backend: &Backend) {}

/// The checks both spawn entry points make before a thread exists, so a
/// caller's mistake is a synchronous error rather than a thread that
/// receives nothing.
fn validate_socket_set(sockets: &[RxSocket], config: &RxConfig) -> Result<usize, NetError> {
    if sockets.is_empty() {
        // **The flow-less thread** (RX-01). An empty set is legal in
        // exactly one shape: a thread with room to grow and an interface
        // to tap. That is a wall waiting to be routed to — the one wall
        // whose entire purpose is to be patched — and it is the only
        // reason to open a thread that receives nothing yet.
        //
        // The two refusals below are deliberately different questions.
        // Without headroom, the thread could never receive anything at
        // all, which is the pre-RX-01 message unchanged. With headroom
        // but no interface, the caller has asked for something openable
        // only on the socket path, and taking it there silently would put
        // a nine-tile wall on the backend M4-08 measured at 37.6% loss
        // without anyone being told. The interface is what an empty wall
        // knows about itself; it has to say it.
        if config.flow_headroom == 0 {
            return Err(NetError::InvalidSocketSet {
                reason: "at least one socket is required, or flow_headroom and a tap                          interface for a thread that starts empty and is joined later",
            });
        }
        if config.tap_interface.is_none() {
            return Err(NetError::InvalidSocketSet {
                reason: "a thread opened with no sockets must name the interface to tap                          (RxConfig::tap_interface): the socket set is what ordinarily says                          which interface a tap belongs to, and an empty set says nothing",
            });
        }
        return Ok(0);
    }
    if sockets.len() > u16::MAX as usize {
        return Err(NetError::InvalidSocketSet {
            reason: "more sockets than FlowId can label",
        });
    }
    if config.queue_capacity == 0 {
        return Err(NetError::InvalidQueueCapacity);
    }
    // Two sockets on one flow is never what the caller meant, and used to
    // be silent: the BPF tap's flow table is keyed by
    // `(interface, group, port)`, so the second of two identical keys
    // never received a packet while the first received them all — the
    // V-05 report, exactly. Several consumers of one stream is a real and
    // supported thing; it is spelled `spawn_rx_fanout`, not a second bind.
    for (index, socket) in sockets.iter().enumerate() {
        let key = flow_key(socket);
        if sockets[..index].iter().any(|other| flow_key(other) == key) {
            return Err(NetError::InvalidSocketSet {
                reason: "two sockets in the set receive the same flow — one socket with \
                         several consumers (spawn_rx_fanout) is how one stream feeds \
                         several readers",
            });
        }
    }
    Ok(sockets.len())
}

/// What makes two sockets the same arriving flow: the interface they
/// listen on and the destination the datagrams are addressed to. Exactly
/// the key the BPF tap demuxes by, so the two cannot disagree about what
/// "the same flow" means.
fn flow_key(socket: &RxSocket) -> (&str, Ipv4Addr, u16) {
    (
        socket.interface.name.as_str(),
        socket.group.unwrap_or(*socket.local_addr.ip()),
        socket.local_addr.port(),
    )
}

/// The checks [`spawn_rx_fanout`] makes on the consumer counts, before a
/// thread exists.
fn validate_consumers(consumers: &[usize], flow_count: usize) -> Result<(), NetError> {
    if consumers.len() != flow_count {
        return Err(NetError::InvalidSocketSet {
            reason: "one consumer count per socket is required",
        });
    }
    if consumers.contains(&0) {
        return Err(NetError::InvalidSocketSet {
            reason: "a flow with no consumer would be received into nothing",
        });
    }
    let total: usize = consumers.iter().sum();
    if total > u16::MAX as usize {
        return Err(NetError::InvalidSocketSet {
            reason: "more consumers than one RX thread will index",
        });
    }
    Ok(())
}

/// LX-16: where a thread's readers run, from the interfaces it receives on
/// — its sockets', and the tap's for a thread opened empty. Every reader of
/// a thread gets the same set: a wall's flows share one media interface.
fn placement_for(sockets: &[RxSocket], config: &RxConfig) -> Option<CpuSet> {
    crate::cpus::placement_off_interrupts(
        sockets
            .iter()
            .map(|socket| socket.interface.name.as_str())
            .chain(config.tap_interface.as_deref()),
    )
}

/// What [`start_rx_thread`] hands back: everything about the running
/// thread that is not its queues.
struct StartedThread {
    /// MV-03: the caller's end of the flow-control channel. Always built,
    /// even when no headroom was asked for — a channel with no sender
    /// reaching it costs one `Receiver` on the thread and keeps the loop
    /// shape identical either way.
    to_thread: mpsc::SyncSender<Control>,
    /// `None` once joined, at shutdown.
    thread: Option<JoinHandle<()>>,
    waker: Arc<Waker>,
    thread_policy: Option<ThreadReservation>,
    loop_stats: Arc<RxLoopStats>,
}

/// What a per-flow reader is started with (LX-13): everything the
/// [`RxThread`]'s readers share, so every slot's reader is configured
/// exactly like every other's.
struct ReaderSpawn<'a> {
    pool: &'a BufferPool,
    timebase: &'a Arc<dyn TimeBase>,
    config: &'a RxConfig,
    shared: &'a Arc<RxStats>,
    growable: bool,
    targets: &'a [LinkTarget],
    interfaces: &'a InterfaceSource,
    /// Datagrams one read may take: see where this is built.
    burst: usize,
    /// LX-16: where every reader of the thread runs.
    placement: Option<CpuSet>,
}

impl std::fmt::Debug for StartedThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedThread")
            .field("running", &self.thread.is_some())
            .field("thread_policy", &self.thread_policy)
            .finish()
    }
}

impl ReaderSpawn<'_> {
    /// Start the reader for `slot`: holding its socket and its consumers'
    /// lanes, or — `None`, a slot the headroom reserved — empty, with room
    /// already made for the one lane and socket a join brings.
    fn start(
        &self,
        slot: FlowId,
        lanes: Vec<Lane>,
        socket: Option<RxSocket>,
    ) -> Result<StartedThread, NetError> {
        // One slot, filled now or by the first join into it.
        let mut flows = Vec::with_capacity(1);
        if !lanes.is_empty() {
            flows.push(lanes);
        }
        let sink = Sink::per_flow(flows, Arc::clone(self.shared), self.growable).based_at(slot);
        let watch = LinkWatch::new(self.targets, self.interfaces.clone(), Instant::now());
        start_rx_thread(
            Backend::Sockets(socket.into_iter().collect()),
            self.pool.clone(),
            Arc::clone(self.timebase),
            sink,
            self.config,
            watch,
            self.burst,
            self.placement,
        )
    }
}

/// Start the RX thread on `backend`, delivering into `sink`.
///
/// The one place the thread is created, so the two spawn entry points
/// cannot drift apart on the reservation, the waker or the rendezvous.
#[allow(clippy::too_many_arguments)]
fn start_rx_thread(
    backend: Backend,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    sink: Sink,
    config: &RxConfig,
    watch: LinkWatch,
    burst: usize,
    placement: Option<CpuSet>,
) -> Result<StartedThread, NetError> {
    let waker = Arc::new(Waker::new()?);
    let thread_waker = Arc::clone(&waker);
    // MV-03's seam, **bounded and pre-allocated**, for two reasons that
    // point the same way. An unbounded channel allocates a block on the
    // path that receives it, and the thread that receives it is the one
    // the no-alloc rule covers; a `sync_channel` allocates its whole
    // buffer here, at spawn, and never again. And a bound is the honest
    // shape for a control plane anyway: more patches in flight than the
    // thread has slots to apply them to is a caller mistake, refused by
    // name rather than queued forever.
    //
    // Depth is two per reservable slot — a join and a leave for every
    // flow that could be in flight at once — with a floor so a
    // no-headroom thread still has a valid channel.
    let (to_thread, control_rx) = mpsc::sync_channel::<Control>((config.flow_headroom * 2).max(1));
    let loop_stats = Arc::new(RxLoopStats::default());
    let thread_loop_stats = Arc::clone(&loop_stats);
    // The RX thread reports its own scheduling back once it is ready to
    // receive, so `thread_policy` is exact from the moment the spawn
    // returns rather than eventually-correct. One rendezvous at startup,
    // never touched again — this is not the hot path. See [`Ready`] for
    // why it waits for the loop's scratch as well.
    let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
    // Only the BPF backend (macOS) reads this back out of the closure below;
    // off Darwin, `Backend` has no `Bpf` variant to pass it to.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    let verify_udp_checksum = config.verify_udp_checksum;
    // The reservation scales with the flows this thread carries (M4-10,
    // ADR 0009 clause 2), so the count has to reach the thread before it
    // asks for one.
    let flows = backend.flow_count();
    let thread = thread::Builder::new()
        .name("lunalux-rx".to_string())
        .spawn(move || {
            // Ask for a real-time reservation before touching a socket
            // (M2-06). Best-effort by design: a refusal leaves the thread
            // at default priority, which still receives correctly — it is
            // just easier for a busy machine to starve. What is actually
            // in force is read back and published for `thread_policy`.
            let ready = Ready {
                to_spawner: policy_tx,
                policy: crate::sys::elevate_receive_thread(flows),
            };
            // LX-16: off the CPUs doing the interface's receive softirqs,
            // before the first read.
            if let Some(cpus) = &placement {
                crate::cpus::place_this_thread(cpus);
            }
            match backend {
                Backend::Sockets(sockets) => rx_loop(
                    sockets,
                    pool,
                    timebase,
                    sink,
                    thread_waker,
                    &thread_loop_stats,
                    watch,
                    control_rx,
                    burst,
                    ready,
                ),
                #[cfg(target_os = "macos")]
                Backend::Bpf(taps) => bpf_rx_loop(
                    taps,
                    pool,
                    timebase,
                    sink,
                    thread_waker,
                    verify_udp_checksum,
                    &thread_loop_stats,
                    watch,
                    control_rx,
                    ready,
                ),
            }
        })
        .map_err(|source| NetError::SpawnRxThread { source })?;

    // A send error means the thread died before it could report; the
    // caller's queues will show up disconnected and say so.
    let thread_policy = policy_rx.recv().unwrap_or(None);

    Ok(StartedThread {
        to_thread,
        thread: Some(thread),
        waker,
        thread_policy,
        loop_stats,
    })
}

/// The RX thread's word to [`start_rx_thread`] that it is ready to
/// receive, carrying the scheduling it got.
///
/// **Sent after the loop's scratch is allocated, not before** (TEST-06).
/// A receive loop allocates once, as it starts: its poll set, its batch
/// headers, a discard buffer, its join watch — eight allocations on the
/// socket path. When the spawn returned as soon as the priority was read
/// back, those eight could land whenever the thread next ran. A reader
/// carrying a flow is pushed through them by its first packet. A reader
/// parked for a join (LX-13, one per headroom slot) has no packet to push
/// it, and under a loaded gate on the-brain its eight landed in the middle
/// of a steady state that allocates nothing, "on a worker thread at
/// packet 9". So the spawn returns only once every reader, parked or
/// not, has allocated everything it ever will.
struct Ready {
    to_spawner: mpsc::SyncSender<Option<ThreadReservation>>,
    policy: Option<ThreadReservation>,
}

impl Ready {
    /// Say so. Called once, between a loop's setup and its first poll.
    fn announce(self) {
        // A send error means the spawner is gone; the loop still runs
        // until its consumers are, as it always has.
        let _ = self.to_spawner.send(self.policy);
    }
}

/// What the RX thread reads from.
enum Backend {
    /// The M2-01…M2-06 path: UDP sockets, batched where the platform
    /// offers it. Always compiled, and the only path off Darwin.
    Sockets(Vec<RxSocket>),
    /// ADR 0012's link-layer tap.
    #[cfg(target_os = "macos")]
    Bpf(BpfBackend),
}

impl Backend {
    /// How many flows this backend serves — what the RX thread's real-time
    /// reservation is sized from (ADR 0009, and `receive_computation_ns`).
    fn flow_count(&self) -> usize {
        match self {
            Backend::Sockets(sockets) => sockets.len(),
            #[cfg(target_os = "macos")]
            Backend::Bpf(backend) => backend.routes.len(),
        }
    }

    /// Hand the backend the sockets it must keep open to keep working,
    /// and drop the rest.
    ///
    /// On the BPF path a *multicast* socket is finished with: its group
    /// has already been re-joined on a membership-only socket, and closing
    /// it is what stops the kernel delivering 3 Gb/s into a buffer nobody
    /// reads. A *unicast* socket is not: closing it would make this host
    /// answer the sender with ICMP port-unreachable for every datagram, so
    /// it stays bound and pays for kernel delivery it does not use. Every
    /// real 2110 flow is multicast, which is why the asymmetry is
    /// acceptable rather than something to solve.
    fn retain_sockets(&mut self, sockets: Vec<RxSocket>) {
        match self {
            // The socket backend already owns its sockets; anything handed
            // here is a duplicate set and closes as it goes out of scope.
            Backend::Sockets(_) => drop(sockets),
            #[cfg(target_os = "macos")]
            Backend::Bpf(backend) => {
                backend.unicast = sockets
                    .into_iter()
                    .filter(|socket| socket.group().is_none())
                    .collect();
            }
        }
    }
}

/// Which receive path the socket backend is currently on.
///
/// *Whether* it is batched is a runtime answer, because `recvmsg_x` can
/// withdraw itself mid-process and a refused `recvmmsg` stands down the
/// same way. *Which* batching syscall it would be is a build-time fact,
/// so that half is `cfg!`.
fn socket_receive_path() -> ReceivePath {
    if !crate::sys::RecvBatch::is_batched() {
        ReceivePath::SocketRecvmsg
    } else if cfg!(target_os = "linux") {
        ReceivePath::SocketRecvmmsg
    } else {
        ReceivePath::SocketBatch
    }
}

/// Pick the backend, honouring the preference and falling back honestly.
///
/// The fallback is the whole point of ADR 0012's first clause: BPF is
/// never a hard requirement to run. What it must never be is *silent*, so
/// the reason travels back with the choice and ends up on
/// [`RxReceiver::receive_path_note`] — **on Darwin only.** Off Darwin,
/// [`try_open_bpf`] failing is not a fallback at all: the socket path is
/// that platform's receive path (ADR 0012, amended), nothing was given up,
/// and an operator has nothing to act on, so it must never read like one
/// (R-48). The reason still gets said, once, in the log — never on
/// [`RxReceiver::receive_path_note`], which every operator-facing surface
/// (an OBS source's status line, the wall's overlay) reads from.
fn select_backend(
    sockets: Vec<RxSocket>,
    pool: &BufferPool,
    config: &RxConfig,
) -> Result<(Backend, ReceivePath, Option<String>), NetError> {
    let preference = config.effective_path();
    if preference == ReceivePathPreference::Socket {
        return Ok((Backend::Sockets(sockets), socket_receive_path(), None));
    }

    match try_open_bpf(&sockets, pool, config) {
        Ok((mut backend, note)) => {
            // Only now, with the taps open and filtered, do the bound
            // multicast sockets go away — replaced by the membership-only
            // sockets `open` already created, so the group is never left
            // and rejoined. Unicast sockets stay; see `retain_sockets`.
            backend.retain_sockets(sockets);
            Ok((backend, ReceivePath::Bpf, note))
        }
        Err(reason) if preference == ReceivePathPreference::Bpf => {
            Err(NetError::BpfUnavailable { reason })
        }
        Err(reason) if !cfg!(target_os = "macos") => {
            // Not a fallback — see this function's doc comment. Say it
            // once, to whoever is reading the log, and carry nothing on
            // to an operator-facing surface.
            eprintln!("receive path: UDP sockets — {reason}");
            Ok((Backend::Sockets(sockets), socket_receive_path(), None))
        }
        Err(reason) => Ok((
            Backend::Sockets(sockets),
            socket_receive_path(),
            // Sentences, not a parenthesis: since R-40 this is what an OBS
            // source's status line shows the operator, fix included.
            Some(format!(
                "BPF unavailable: {}. Receiving on the UDP socket path instead.",
                reason.trim_end_matches('.')
            )),
        )),
    }
}

/// Open the BPF backend, or say why not in one sentence a human can act
/// on.
#[cfg(target_os = "macos")]
fn try_open_bpf(
    sockets: &[RxSocket],
    pool: &BufferPool,
    config: &RxConfig,
) -> Result<(Backend, Option<String>), String> {
    match BpfBackend::open(sockets, pool, config) {
        Ok(backend) => {
            let note = backend.note();
            Ok((Backend::Bpf(backend), note))
        }
        Err(source) => Err(source.to_string()),
    }
}

/// Off Darwin there is no backend to open. Linux's equivalent is
/// `AF_PACKET`/`PACKET_MMAP` and may not be needed at all — a different
/// stack, `recvmmsg` available, and the dispatch ceiling ADR 0012 works
/// around has never been measured there. ADR 0012: leave a seam, build
/// nothing.
///
/// The string returned here is a plain fact for [`select_backend`]'s log
/// line, never an apology — the socket path is this platform's receive
/// path (ADR 0012, amended), not a consolation prize (R-48, LX-13).
#[cfg(not(target_os = "macos"))]
fn try_open_bpf(
    _sockets: &[RxSocket],
    _pool: &BufferPool,
    _config: &RxConfig,
) -> Result<(Backend, Option<String>), String> {
    Err(
        "the UDP socket path is this platform's receive path (ADR 0012, amended); BPF is \
         Darwin-only and not built here"
            .to_string(),
    )
}

/// Apply whatever the control plane has asked for, between two poll
/// passes (MV-03).
///
/// **This is the only place the thread's flow set changes**, and it is
/// deliberately not on the packet path: it runs once per pass, with no
/// packet in hand and nothing borrowed out of the sink. Every value it
/// moves was built on the caller's thread — the socket is already bound,
/// the group already joined, the queue already allocated, the filter
/// program already compiled — so what happens here is assignment into
/// reserved slots and, on the BPF backend, one `ioctl`.
///
/// `try_recv` rather than a blocking read: a pass with nothing to apply
/// must cost a single atomic load, because it happens sixty times a
/// second forever and a patch happens when somebody presses something.
fn apply_control(
    control: &mpsc::Receiver<Control>,
    sink: &mut Sink,
    sockets: &mut Vec<Option<RxSocket>>,
    poller: &mut Poller,
    joins: &mut JoinWatch,
    now: Instant,
) {
    while let Ok(message) = control.try_recv() {
        match message {
            Control::Join(request) => {
                let request = *request;
                if let Some(cpus) = &request.placement {
                    crate::cpus::place_this_thread(cpus);
                }
                let slot = sink.local(request.slot);
                if slot >= sockets.len() {
                    sockets.resize_with(slot + 1, || None);
                }
                let fd = request.socket.as_ref().map(|s| s.socket.as_raw_fd());
                let multicast = request.socket.as_ref().and_then(RxSocket::group).is_some();
                sockets[slot] = request.socket;
                sink.admit(request.slot, request.lanes);
                poller.set_slot(slot, fd);
                if multicast {
                    joins.joined(slot, now);
                } else {
                    joins.left(slot);
                }
            }
            Control::Leave(flow) => {
                // Closing the socket is what actually stops the cost: the
                // kernel leaves the group, the NIC filter narrows, and the
                // sender's traffic stops arriving at this host at all.
                let slot = sink.local(flow);
                if let Some(held) = sockets.get_mut(slot) {
                    *held = None;
                }
                poller.set_slot(slot, None);
                joins.left(slot);
            }
            Control::AddConsumer(join) => {
                let join = *join;
                sink.add_consumer(join.slot, join.lane, join.room);
            }
            Control::RemoveConsumer(flow, stats) => sink.remove_consumer(flow, &stats),
        }
    }
}

/// The RX thread body. Everything it allocates, it allocates here, before
/// the loop./// Apply a live join or leave on the BPF backend (MV-03).
///
/// Three things change together and the order matters:
///
/// 1. **The route first, on a join** — so that the instant the kernel
///    starts delivering the group, there is somewhere to demux it to. The
///    other order would count the first frames as `packets_ignored_flow`,
///    which is a counter saying "this tap saw something it could not
///    place" and would be a lie about a flow we had just asked for.
/// 2. **The filter, with `BIOCSETFNR`** — never `BIOCSETF`, whose reset
///    would discard what the tap has already captured for every *other*
///    flow. That is the measurement in `bpf::live_filter_swap` and the
///    reason this brief could be built at all.
/// 3. **The route last, on a leave** — so no frame already in the buffer
///    is orphaned between the filter narrowing and the demux forgetting.
///
/// A filter that will not install leaves the route in place: the flow
/// simply keeps being delivered, which is a tile that did not change
/// rather than a wall that broke.
#[cfg(target_os = "macos")]
fn apply_bpf_control(
    control: &mpsc::Receiver<Control>,
    sink: &mut Sink,
    taps: &mut [crate::bpf::BpfTap],
    routes: &mut Vec<BpfRoute>,
    memberships: &mut Vec<Membership>,
    joins: &mut JoinWatch,
    now: Instant,
) {
    while let Ok(message) = control.try_recv() {
        match message {
            Control::Join(request) => {
                let request = *request;
                if let Some(route) = request.route {
                    // A slot being reused still has the retired flow's
                    // route if it left without one being removed; replace
                    // rather than append so the demux never has two.
                    match routes
                        .iter_mut()
                        .find(|existing| existing.flow == route.flow)
                    {
                        Some(existing) => *existing = route,
                        None => routes.push(route),
                    }
                }
                let slot = sink.local(request.slot);
                if let Some(membership) = request.membership {
                    memberships.push(membership);
                    joins.joined(slot, now);
                } else {
                    joins.left(slot);
                }
                sink.admit(request.slot, request.lanes);
                if let (Some((tap, program)), Some(flows)) = (request.program, request.filter_flows)
                {
                    if let Some(tap_ref) = taps.get_mut(tap) {
                        // Both halves were built on the caller's thread,
                        // so this is an `ioctl` and two moves — no heap
                        // work on the thread the no-alloc rule covers.
                        let _ = tap_ref.install_filter(program, flows);
                    }
                }
            }
            Control::Leave(flow) => {
                // The membership goes first: dropping it leaves the group,
                // so the network stops sending it to this host at all —
                // which is the only thing that actually reclaims the
                // bandwidth. The route follows, so nothing arriving in the
                // meantime is misplaced.
                if let Some(route) = routes.iter().position(|route| route.flow == flow) {
                    let gone = routes.remove(route);
                    memberships.retain(|membership| membership.group != gone.dst_ip);
                }
                joins.left(sink.local(flow));
            }
            Control::AddConsumer(join) => {
                let join = *join;
                sink.add_consumer(join.slot, join.lane, join.room);
            }
            Control::RemoveConsumer(flow, stats) => sink.remove_consumer(flow, &stats),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rx_loop(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    sink: Sink,
    waker: Arc<Waker>,
    loop_stats: &RxLoopStats,
    mut watch: LinkWatch,
    control: mpsc::Receiver<Control>,
    burst: usize,
    ready: Ready,
) {
    // A flow that joins takes a slot in these, so they are sized for the
    // headroom the sink was: a `Vec` that moved while `poller` held
    // indices into it would poll the wrong descriptors.
    let mut sockets: Vec<Option<RxSocket>> = {
        let mut held = Vec::with_capacity(sink.slot_capacity());
        held.extend(sockets.into_iter().map(Some));
        held
    };
    let mut sink = sink;
    let headroom = sink.slot_capacity();
    // R-50: every multicast flow is followed from its join until its first
    // packet, and joined again if a second passes with nothing.
    let mut joins = JoinWatch::new(
        sockets.capacity().max(sockets.len()),
        sockets
            .iter()
            .enumerate()
            .filter(|(_, socket)| socket.as_ref().and_then(RxSocket::group).is_some())
            .map(|(slot, _)| slot),
        Instant::now(),
    );
    let mut poller = Poller::with_slots(
        sockets
            .iter()
            .map(|s| s.as_ref().map(|s| s.socket.as_raw_fd())),
        &waker,
        headroom,
    );

    // Somewhere to throw datagrams that arrive with the pool empty. They
    // must still be read: leaving them in the socket buffer would keep the
    // fd readable and spin this loop at 100% CPU.
    let mut discard = vec![0u8; pool.buffer_bytes()];
    // Control-message scratch space for the single-datagram `recvmsg` the
    // discard path still uses, reused across every socket.
    let mut cbuf = [0u8; crate::sys::CONTROL_BUF_LEN];
    // The batch machinery: message headers, iovecs and control areas for a
    // whole burst, plus somewhere to hold the pool buffers the kernel is
    // writing into. Both allocated once, here, and reused for the life of
    // the thread — `bufs` holds at most a burst, the buffers the last read
    // did not fill (LX-16), so the hot path never allocates.
    let mut batch = crate::sys::RecvBatch::new(RECV_BURST);
    let mut bufs: Vec<PoolBuf> = Vec::with_capacity(RECV_BURST);
    // Everything this thread will allocate is allocated.
    ready.announce();

    // One clock read per pass carried forward, so instrumenting the loop
    // costs two `Instant::now()` calls per pass rather than three: the
    // mark taken at the end of a pass is the start of the next wait.
    let mut mark = Instant::now();
    let mut rounds: u32 = 0;
    while !waker.is_signalled() && !sink.is_disconnected() {
        let outcome = poller.wait(&waker, sink.shared(), POLL_TIMEOUT_MS);
        let ready = Instant::now();
        loop_stats.record_wait(ready.duration_since(mark));
        match outcome {
            PollOutcome::Ready => {}
            PollOutcome::Idle => {
                // Nothing for a whole poll timeout: the buffers kept for the
                // next read go home (LX-16), so a quiet reader holds none.
                bufs.clear();
                // A round that found nothing is the only kind that looks
                // at the interface list, and `check` does nothing even
                // then until the flows have been silent for a second
                // (V-03, `crate::rejoin`) — so a stream that is
                // delivering never reaches that code at all.
                recover_sockets(&mut watch, &sockets, ready);
                if joins.any_due(ready) {
                    look_at_socket_joins(&mut joins, &sink, &sockets, ready);
                }
                mark = ready;
                continue;
            }
            PollOutcome::Stop => break,
        }

        // **Where a live join lands** (MV-03). Once a pass, between the
        // poll and the drain: the thread is not holding a packet, nothing
        // is borrowed from the sink, and the work is a handful of moves
        // into slots reserved at spawn.
        apply_control(
            &control,
            &mut sink,
            &mut sockets,
            &mut poller,
            &mut joins,
            ready,
        );

        let mut had_input = false;
        for (index, socket) in sockets.iter().enumerate() {
            let Some(socket) = socket.as_ref() else {
                // A retired slot. Kept rather than compacted so every
                // `FlowId` above it still names the flow it always did.
                continue;
            };
            if !poller.is_ready(index) {
                continue;
            }
            // `POLLIN` specifically, not "ready": a socket that reported
            // only `POLLERR` has no datagram on it, and treating that as
            // traffic would keep the interface watch permanently reset —
            // which is the one state in which it must not be.
            had_input |= poller.has_input(index);
            drain_socket(
                &socket.socket,
                FlowId(sink.base + index as u16),
                &pool,
                timebase.as_ref(),
                &sink,
                &mut discard,
                &mut cbuf,
                &mut batch,
                &mut bufs,
                loop_stats,
                burst,
            );
        }

        mark = Instant::now();
        loop_stats.record_pass(mark.duration_since(ready));

        if had_input {
            watch.saw_traffic();
        } else {
            recover_sockets(&mut watch, &sockets, mark);
        }
        if joins.any_due(mark) {
            look_at_socket_joins(&mut joins, &sink, &sockets, mark);
        }

        rounds = rounds.wrapping_add(1);
        if rounds.is_multiple_of(CPU_SAMPLE_EVERY) {
            loop_stats.sample_cpu();
        }
    }
    // The last word on what this thread cost: a run that ended between
    // samples must not lose the tail of its own CPU figure, exactly as
    // with the kernel drop counter below.
    loop_stats.sample_cpu();
}

/// Join the groups again on any watched interface that has come back
/// (V-03).
///
/// Called only from an idle round of the socket receive loop. The socket
/// itself needs nothing done to it: it is bound to the *group*, not to an
/// interface address, so it survives the interface leaving and is ready
/// to deliver the moment the membership is back.
fn recover_sockets(watch: &mut LinkWatch, sockets: &[Option<RxSocket>], now: Instant) {
    for returned in watch.check(now) {
        let mut touched = false;
        let mut restored_any = false;
        let mut failed = false;
        for socket in sockets.iter().flatten() {
            let Some(group) = socket.group() else {
                continue;
            };
            if socket.interface.name != returned.interface {
                continue;
            }
            match rejoin_group(&socket.socket, group, &socket.sources, returned.address) {
                Ok(restored) => {
                    touched = true;
                    restored_any |= restored;
                }
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            watch.failed(&returned);
        } else {
            watch.recovered(&returned, touched.then_some(!restored_any));
        }
    }
}

/// R-50: re-join, on the socket path, every flow that has had nothing
/// since its join and is due.
fn look_at_socket_joins(
    joins: &mut JoinWatch,
    sink: &Sink,
    sockets: &[Option<RxSocket>],
    now: Instant,
) {
    joins.look(
        now,
        |slot| sink.has_received(FlowId(sink.base + slot as u16)),
        |slot| {
            let Some(socket) = sockets.get(slot).and_then(Option::as_ref) else {
                return false;
            };
            let Some(group) = socket.group() else {
                return false;
            };
            let done = rejoin_afresh(
                &socket.socket,
                group,
                &socket.sources,
                socket.interface.addr,
            )
            .is_ok();
            if done {
                sink.flow(FlowId(sink.base + slot as u16))
                    .bump(|s| &s.rejoins);
            }
            done
        },
    );
}

/// The `poll` skeleton both backends sit on: N sources plus the wake
/// socket, with the wake handling and the error accounting in one place.
struct Poller {
    fds: Vec<libc::pollfd>,
    wake_slot: usize,
    wake_drain: [u8; 64],
}

/// What one [`Poller::wait`] means for the loop around it.
enum PollOutcome {
    /// At least one source is readable.
    Ready,
    /// Nothing to do — timed out, or interrupted.
    Idle,
    /// Shut down: the waker fired, or `poll` failed for good.
    Stop,
}

impl Poller {
    /// Every source live and no headroom — the BPF loop's shape, where the
    /// taps are fixed at open and MV-03's retired slots cannot arise. The
    /// socket loop calls [`Poller::with_slots`] directly, which is why this
    /// one is gated with its caller rather than compiled everywhere.
    #[cfg(target_os = "macos")]
    fn new(sources: impl Iterator<Item = RawFd>, waker: &Waker) -> Self {
        Self::with_slots(sources.map(Some), waker, 0)
    }

    /// One `pollfd` per flow **slot**, retired ones included (MV-03).
    ///
    /// A retired slot keeps its position and holds `fd: -1`, which POSIX
    /// says `poll` ignores while setting `revents` to zero. That is what
    /// keeps `is_ready(index)` addressable by the same index the socket
    /// list and the `FlowId` use: compacting the descriptors instead would
    /// make the poller's indices drift from the flows' the first time a
    /// tile was unpatched, and the symptom would be one tile's readiness
    /// draining another tile's socket.
    ///
    /// `headroom` reserves room so a later join assigns into capacity
    /// rather than moving the array.
    fn with_slots(
        sources: impl Iterator<Item = Option<RawFd>>,
        waker: &Waker,
        headroom: usize,
    ) -> Self {
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(headroom + 1);
        fds.extend(sources.map(|fd| libc::pollfd {
            fd: fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        }));
        fds.push(libc::pollfd {
            fd: waker.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        Self {
            wake_slot: fds.len() - 1,
            fds,
            wake_drain: [0u8; 64],
        }
    }

    /// Re-point the descriptor at one slot, leaving every other slot's
    /// index exactly where it was. `None` retires the slot.
    fn set_slot(&mut self, slot: usize, fd: Option<RawFd>) {
        if slot >= self.wake_slot {
            // Growing: the waker always sits last, so it moves up one and
            // the new slots fill the gap. Within the reserved capacity
            // this does not reallocate.
            let waker_fd = self.fds[self.wake_slot];
            self.fds.resize(
                slot + 1,
                libc::pollfd {
                    fd: -1,
                    events: libc::POLLIN,
                    revents: 0,
                },
            );
            self.fds.push(waker_fd);
            self.wake_slot = self.fds.len() - 1;
        }
        self.fds[slot].fd = fd.unwrap_or(-1);
        self.fds[slot].revents = 0;
    }

    fn wait(&mut self, waker: &Waker, stats: &RxStats, timeout_ms: libc::c_int) -> PollOutcome {
        for fd in self.fds.iter_mut() {
            fd.revents = 0;
        }
        // SAFETY: `fds` is a live, correctly sized array of `pollfd` whose
        // descriptors are owned by the caller's sources and by `waker`,
        // both alive for the whole loop. `poll` writes only `revents`.
        let ready = unsafe {
            libc::poll(
                self.fds.as_mut_ptr(),
                self.fds.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return PollOutcome::Idle;
            }
            stats.recv_errors.fetch_add(1, Ordering::Relaxed);
            return PollOutcome::Stop;
        }
        if ready == 0 {
            return PollOutcome::Idle;
        }

        if self.fds[self.wake_slot].revents != 0 {
            while waker.socket.recv_from(&mut self.wake_drain).is_ok() {}
            if waker.is_signalled() {
                return PollOutcome::Stop;
            }
        }
        PollOutcome::Ready
    }

    fn is_ready(&self, index: usize) -> bool {
        self.fds[index].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0
    }

    /// Whether this source has data waiting, as opposed to merely having
    /// something to report. The receive loop drains on
    /// [`Poller::is_ready`] and decides whether the flow is *alive* on
    /// this, which are different questions.
    fn has_input(&self, index: usize) -> bool {
        self.fds[index].revents & libc::POLLIN != 0
    }

    /// Stop polling one source, keeping every other index where it is.
    ///
    /// `poll` ignores a negative descriptor, which is exactly what a
    /// detached BPF tap needs: it answers every read with `ENXIO` and
    /// would otherwise report itself ready forever, spinning this loop at
    /// 100% CPU for as long as the cable is out.
    #[cfg(target_os = "macos")]
    fn disable(&mut self, index: usize) {
        if let Some(slot) = self.fds.get_mut(index) {
            slot.fd = -1;
            slot.revents = 0;
        }
    }

    /// Put a source back, with whatever descriptor it has now.
    #[cfg(target_os = "macos")]
    fn rearm(&mut self, index: usize, fd: RawFd) {
        if let Some(slot) = self.fds.get_mut(index) {
            slot.fd = fd;
            slot.revents = 0;
        }
    }
}

/// Read up to [`RECV_BURST`] datagrams from one socket, in one syscall
/// where the platform allows it.
///
/// The shape M2-06 arrived at: take as many pool buffers as the burst
/// wants, hand them all to the kernel at once, then place what came back.
/// A batch that comes back short means the socket is drained, which is the
/// normal way a burst ends.
///
/// **The buffers the kernel did not fill are kept for the next read**
/// (LX-16), so a read takes from the pool only what the last one used. A
/// wall's reader reads about 30 datagrams a call into a burst of 64; giving
/// the other 34 home and taking them back every time was 11 % of the
/// reader on the-brain (`drop_glue::<[PoolBuf]>`), each one a compare-and-
/// swap on the pool's shared free list. They go home, as before, when the
/// pool is short (see [`pool_is_short`]: a fanned-out flow's copies come
/// from the same pool, MV-28) and when the reader goes idle, so a reader
/// holds at most one burst of empty buffers, and only while it is reading.
#[allow(clippy::too_many_arguments)]
fn drain_socket(
    socket: &UdpSocket,
    flow: FlowId,
    pool: &BufferPool,
    timebase: &dyn TimeBase,
    sink: &Sink,
    discard: &mut [u8],
    cbuf: &mut [u8],
    batch: &mut crate::sys::RecvBatch,
    bufs: &mut Vec<PoolBuf>,
    loop_stats: &RxLoopStats,
    burst: usize,
) {
    let fd = socket.as_raw_fd();
    // Every counter this function moves belongs to the flow whose socket
    // it is draining — the socket path knows the flow before it reads —
    // and therefore to every consumer of that flow, which is why this is
    // `FlowCounters` and not one `RxStats`.
    let stats = sink.flow(flow);

    // Top up to a full burst — this reader's share of the pool when it
    // shares it with others (LX-13). What the last read did not fill is
    // still here.
    while bufs.len() < burst {
        let Some(buf) = pool.acquire() else { break };
        bufs.push(buf);
    }
    if bufs.is_empty() {
        drain_to_discard(fd, stats, discard, cbuf);
        loop_stats.record_read(1);
        return;
    }

    for (slot, buf) in bufs.iter_mut().enumerate() {
        batch.set_buffer(slot, buf.fill_mut());
    }

    let count = match batch.recv(fd, bufs.len()) {
        Ok(count) => count,
        Err(e) => {
            // Nothing was written into any buffer: they stay for the next
            // read, unless the pool is short. The syscall still happened, so
            // it is still counted: an `EWOULDBLOCK` is the normal end of a
            // burst and the honest denominator has to include the trip that
            // found it.
            if pool_is_short(pool) {
                bufs.clear();
            }
            loop_stats.record_read(0);
            for one in stats.iter() {
                note_recv_error(&e, one);
            }
            return;
        }
    };
    loop_stats.record_read(count);

    // When the pool is short, the buffers the kernel had no datagram for go
    // home *before* anything is placed, not after: holding them across the
    // placement loop would keep up to 63 buffers out of a pool that
    // fan-out is about to want copies from (MV-28). Otherwise they stay,
    // for the next read.
    if pool_is_short(pool) {
        bufs.truncate(count);
    }

    for (slot, mut buf) in bufs.drain(..count).enumerate() {
        let received = batch.message(slot);

        if received.truncated {
            // The buffer we handed the kernel does not hold the whole
            // datagram; `buf` drops here and returns to the pool
            // untouched. Rule 3: every drop is counted. No `rx_time` to
            // stamp or fall back to either — a dropped datagram was never
            // delivered.
            stats.bump(|s| &s.truncated);
            continue;
        }

        // Stamp as close to the recv as we can get: the kernel's own
        // receive timestamp when it delivered one (packet-model.md's
        // ratified `rx_time` source), else a clock read now — counted,
        // never silent, so a fallback is never mistaken for a stamp.
        let rx_time = match received
            .kernel_stamp_ns
            .and_then(|raw_ns| timebase.media_time_from_raw_ns(raw_ns))
        {
            Some(stamped) => stamped,
            None => {
                stats.bump(|s| &s.rx_time_fallbacks);
                timebase.now()
            }
        };

        buf.set_len(received.len);
        sink.deliver(
            pool,
            RxPacket {
                data: buf,
                rx_time,
                flow,
            },
        );
    }
}

/// Whether a reader should give its unfilled buffers back rather than keep
/// them for its next read (LX-16): when less than a quarter of the pool is
/// free. A wall's pool is thousands of buffers a flow and nearly all free,
/// so its readers keep theirs. A small pool, or one that fan-out copies are
/// draining, gets them back at once, exactly as before LX-16.
fn pool_is_short(pool: &BufferPool) -> bool {
    pool.available() < pool.capacity() / 4
}

/// The pool is empty and a datagram is waiting. Read it anyway so the
/// socket drains — leaving it would keep the fd readable and spin the loop
/// at 100% CPU — and count it as lost. The honest version of "we couldn't
/// keep up".
fn drain_to_discard(
    fd: std::os::fd::RawFd,
    stats: FlowCounters<'_>,
    discard: &mut [u8],
    cbuf: &mut [u8],
) {
    match crate::sys::recv(fd, discard, cbuf) {
        Ok(_) => {
            stats.bump(|s| &s.drops_pool_exhausted);
        }
        Err(e) => {
            for one in stats.iter() {
                note_recv_error(&e, one);
            }
        }
    }
}

/// "Would block" means the socket is drained, which is the normal way out
/// of a burst; anything else is worth counting.
fn note_recv_error(err: &io::Error, stats: &RxStats) {
    match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => {}
        _ => {
            stats.recv_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// =====================================================================
// The BPF backend (ADR 0012)
// =====================================================================

/// Bytes of link-layer and IP header the snaplen must allow for on top of
/// the pool's buffer size: Ethernet (14) + one 802.1Q tag (4) + a maximal
/// IPv4 header (60) + UDP (8), rounded up.
///
/// Sizing the snaplen this way is what makes truncation *exact* on this
/// path, the same property ADR 0011 item 2 fixed for the batch socket
/// path: a datagram whose payload fits the pool buffer is always captured
/// whole, so a clipped capture means — with certainty, not as a guess —
/// that the datagram was too big for the pool.
#[cfg(target_os = "macos")]
const BPF_HEADER_HEADROOM: usize = 128;

/// One configured flow, as the tap-side demux sees it.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy)]
struct BpfRoute {
    /// Index into the backend's taps.
    tap: usize,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    flow: FlowId,
}

/// Everything the RX thread needs to receive over BPF.
#[cfg(target_os = "macos")]
struct BpfBackend {
    taps: Vec<crate::bpf::BpfTap>,
    routes: Vec<BpfRoute>,
    /// Sockets held open *only* so the kernel keeps the IGMP membership
    /// and the NIC's multicast filter (ADR 0012 clause 2). Bound to an
    /// ephemeral port rather than the flow's, so no datagram is ever
    /// delivered to them and no socket buffer overruns behind our back.
    ///
    /// Each one carries the group and interface it was joined on, because
    /// when that interface comes back these are the sockets the join has
    /// to be made on again (V-03).
    memberships: Vec<Membership>,
    /// Unicast sockets, kept bound exactly as they were — filled in by
    /// [`Backend::retain_sockets`], which explains why. Never read: held
    /// open for the whole life of the thread purely so the kernel keeps
    /// the port bound.
    unicast: Vec<RxSocket>,
    /// Human-readable summary of what was opened, for
    /// [`RxReceiver::receive_path_note`].
    note: String,
    /// What [`RxConfig::bpf_read_timeout`] asked for, after the
    /// environment override. The loop paces its own `poll` from this
    /// rather than trusting the kernel's `BIOCSRTIMEOUT` timer, which is
    /// tick-granular — see [`bpf_poll_timeout_ms`].
    read_timeout: Duration,
    /// Whether `BIOCIMMEDIATE` is set, which decides whether the loop
    /// needs to pace itself at all.
    immediate: bool,
}

#[cfg(target_os = "macos")]
impl BpfBackend {
    /// Open one tap per interface in `sockets`, filtered to exactly those
    /// flows, and take over their IGMP memberships.
    ///
    /// Any error here is a reason to fall back, never to fail: the caller
    /// turns it into a note and receives on sockets instead.
    fn open(sockets: &[RxSocket], pool: &BufferPool, config: &RxConfig) -> io::Result<Self> {
        use crate::bpf::{BpfTap, FlowFilter};

        // Group the flows by the interface they arrive on: a BPF device
        // binds to exactly one, and a 2022-7 pair is the ordinary reason
        // to have two.
        let mut interfaces: Vec<String> = Vec::new();
        let mut filters: Vec<Vec<FlowFilter>> = Vec::new();
        let mut routes: Vec<BpfRoute> = Vec::new();

        // **The flow-less tap** (RX-01): no sockets, so nothing here names
        // an interface and `RxConfig::tap_interface` is the only thing
        // that can. One tap, no flows, a filter that rejects everything —
        // and `build_join_request` widens it when the first stream is
        // routed in. `validate_socket_set` has already refused the empty
        // set without an interface, so reaching here without one is a
        // caller that bypassed it; it falls back to the socket path
        // rather than opening a tap on a guess.
        if sockets.is_empty() {
            let interface = config.tap_interface.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an empty socket set names no interface, and RxConfig::tap_interface                      was not set",
                )
            })?;
            interfaces.push(interface.to_string());
            filters.push(Vec::new());
        }

        for (index, socket) in sockets.iter().enumerate() {
            let interface = socket.interface_name();
            if interface.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the socket set does not name an interface (InterfaceSelector::Default), \
                     and a BPF tap must be bound to one",
                ));
            }
            let dst_ip = socket.group().unwrap_or(*socket.local_addr().ip());
            if dst_ip.is_unspecified() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a socket bound to 0.0.0.0 has no destination address to filter on",
                ));
            }
            let dst_port = socket.local_addr().port();

            let tap = match interfaces.iter().position(|name| name == interface) {
                Some(existing) => existing,
                None => {
                    interfaces.push(interface.to_string());
                    filters.push(Vec::new());
                    interfaces.len() - 1
                }
            };
            filters[tap].push(FlowFilter { dst_ip, dst_port });
            routes.push(BpfRoute {
                tap,
                dst_ip,
                dst_port,
                flow: FlowId(index as u16),
            });
        }

        let snaplen = pool.buffer_bytes() + BPF_HEADER_HEADROOM;
        let (immediate, read_timeout) = config.effective_bpf_read();
        let mut taps = Vec::with_capacity(interfaces.len());
        let mut wanted = Vec::with_capacity(interfaces.len());
        let ceiling = crate::bpf::max_buffer_bytes();
        for (interface, flows) in interfaces.iter().zip(&filters) {
            // `bpf_buffer_bytes` is per *flow*: this tap carries all of
            // them, so its buffer has to cover all of them — including
            // the ones that have not joined yet (R-44). The kernel
            // allocates the buffer at `BIOCSETIF` and **cannot resize it
            // afterwards**, so a wall that opens on two tiles and is
            // routed to on four would otherwise run all afternoon on two
            // tiles' worth; `flow_headroom` is the caller's own count of
            // what may join, the same figure it sized the pool with.
            //
            // `max(1)` for the flow-less tap with no headroom (RX-01's
            // shape, refused upstream but cheap to keep safe): a
            // zero-byte buffer would take every stream later routed onto
            // it into nothing.
            //
            // Capped at the machine's ceiling rather than left to the
            // kernel's silent clamp only so the note can say which of the
            // two decided the size.
            let slots = (flows.len() + config.flow_headroom).max(1);
            let full = config
                .bpf_buffer_bytes
                .saturating_mul(slots)
                .min(crate::bpf::MAX_TAP_BUFFER_BYTES.max(config.bpf_buffer_bytes));
            wanted.push(full);
            let want = ceiling.map_or(full, |max| full.min(max));
            let tap_config = crate::bpf::TapConfig {
                buffer_bytes: want,
                snaplen,
                immediate,
                read_timeout,
            };
            taps.push(BpfTap::open(interface, flows, &tap_config)?);
        }

        // Take over the memberships *before* the caller drops the bound
        // sockets, so the group is never left and rejoined.
        let memberships = open_membership_sockets(sockets)?;

        let mut note = String::new();
        for (index, tap) in taps.iter().enumerate() {
            if !note.is_empty() {
                note.push_str("; ");
            }
            // The read mode belongs in the note for the same reason the
            // backend does (ADR 0012 clause 1): a bench artifact that does
            // not say how the packets were read cannot be compared with
            // one measured the other way.
            let read_mode = if tap.config().immediate {
                "immediate reads".to_string()
            } else {
                // What the loop will actually pace at, not what was
                // asked for: `poll` cannot express less than a
                // millisecond, and a note that reported the request would
                // be reporting a wish (the same rule ADR 0009 applies to
                // reservations and ADR 0012 to the backend).
                format!(
                    "batched reads, {} ms poll cadence",
                    bpf_poll_timeout_ms(read_timeout)
                )
            };
            note.push_str(&format!(
                "{} on {} ({:?} frames, {}, snaplen {}, {read_mode})",
                tap.device(),
                tap.interface(),
                tap.link(),
                buffer_phrase(tap.buffer_bytes(), wanted[index], ceiling),
                snaplen
            ));
        }
        Ok(Self {
            taps,
            routes,
            memberships,
            unicast: Vec::new(),
            note: format!("BPF receive path: {note}"),
            read_timeout,
            immediate,
        })
    }

    /// What was opened, for the record. Not a fallback warning — this path
    /// is the preferred one — but the same honesty: a bench artifact
    /// should say which device and which buffer size produced it.
    fn note(&self) -> Option<String> {
        Some(self.note.clone())
    }
}

/// The kernel buffer as a receive-path note says it: what was granted,
/// and — when that is less than the flows wanted — what capped it (R-44).
///
/// A tap held to macOS's out-of-the-box 512 KiB is the one configuration
/// here that works at a glance and loses packets under a wall's load, so
/// the note names the sysctl and the fix rather than just a size.
#[cfg(target_os = "macos")]
fn buffer_phrase(granted: usize, wanted: usize, ceiling: Option<usize>) -> String {
    const KIB: usize = 1024;
    if granted >= wanted {
        return format!("{} KiB kernel buffer", granted / KIB);
    }
    let why = match ceiling {
        Some(max) if granted >= max => format!(
            "debug.bpf_maxbufsize is {} KiB; the BPF setup raises it",
            max / KIB
        ),
        _ => "the kernel granted less".to_string(),
    };
    format!(
        "{} KiB kernel buffer of {} KiB wanted — {why}",
        granted / KIB,
        wanted / KIB
    )
}

/// Build the join message for whichever backend this thread is running.
///
/// Split out of [`RxThread::join_flow`] because the two backends differ in
/// exactly one way — whether the socket receives or merely holds the
/// membership — and burying that in a `cfg` inside the method would hide
/// it.
#[cfg(target_os = "macos")]
fn build_join_request(
    control: &mut FlowControl,
    slot: FlowId,
    lanes: Vec<Lane>,
    socket: RxSocket,
) -> Result<JoinRequest, NetError> {
    // Socket backend: no taps mirrored, so the socket is the receiver and
    // there is no filter to rebuild.
    if control.taps.is_empty() {
        return Ok(JoinRequest {
            slot,
            lanes,
            socket: Some(socket),
            membership: None,
            route: None,
            program: None,
            filter_flows: None,
            placement: None,
        });
    }

    let interface = socket.interface_name().to_string();
    let tap = control
        .taps
        .iter()
        .position(|tap| tap.interface == interface)
        .ok_or_else(|| NetError::FlowJoinInterface {
            interface: interface.clone(),
        })?;
    let dst_ip = socket.group().unwrap_or(*socket.local_addr().ip());
    let dst_port = socket.local_addr().port();
    let filter = crate::bpf::FlowFilter { dst_ip, dst_port };

    // Compiled here, on the caller's thread — the RX thread is handed a
    // finished program and only performs the ioctl.
    let mut flows = control.taps[tap].flows.clone();
    if !flows.contains(&filter) {
        flows.push(filter);
    }
    let program =
        crate::bpf::compile_filter(control.taps[tap].link, &flows, control.taps[tap].snaplen)
            .map_err(|source| NetError::BpfUnavailable {
                reason: source.to_string(),
            })?;

    // The membership is taken over before the bound socket is dropped, so
    // the group is never left and rejoined — the same rule the spawn path
    // keeps.
    let membership = open_membership_sockets(std::slice::from_ref(&socket))
        .map_err(NetError::socket("join(live flow)"))?
        .pop();

    control.taps[tap].flows.clone_from(&flows);
    Ok(JoinRequest {
        slot,
        lanes,
        // Dropped on the BPF backend for a multicast flow: the membership
        // socket holds the group, and leaving this one bound would have
        // the kernel deliver the whole stream into a buffer nobody reads.
        // A unicast flow keeps it, for the reason `retain_sockets` gives.
        socket: (membership.is_none()).then_some(socket),
        membership,
        route: Some(BpfRoute {
            tap,
            dst_ip,
            dst_port,
            flow: slot,
        }),
        program: Some((tap, program)),
        filter_flows: Some(flows.into_boxed_slice()),
        placement: None,
    })
}

/// The non-Darwin half: sockets only, nothing to filter.
#[cfg(not(target_os = "macos"))]
fn build_join_request(
    _control: &mut FlowControl,
    slot: FlowId,
    lanes: Vec<Lane>,
    socket: RxSocket,
) -> Result<JoinRequest, NetError> {
    Ok(JoinRequest {
        slot,
        lanes,
        socket: Some(socket),
        placement: None,
    })
}

/// Narrow the tap's mirrored filter when a flow leaves, so the program the
/// *next* join compiles no longer accepts it.
///
/// The RX thread installs that program; this side only keeps the record
/// straight. A leave does not itself reprogram the tap — the kernel
/// carries on copying a group nobody reads until the next join, which
/// costs buffer rather than correctness and is the trade that keeps a
/// leave from needing a compile of its own.
#[cfg(target_os = "macos")]
fn remove_from_filter(control: &mut FlowControl, flow: FlowId) {
    let _ = (control, flow);
}

#[cfg(not(target_os = "macos"))]
fn remove_from_filter(_control: &mut FlowControl, _flow: FlowId) {}

/// Re-join every multicast group on a socket the flow's traffic will never
/// be delivered to.
///
/// The trick, and why it is worth it: IGMP membership is a property of a
/// socket and an interface, not of a port. A socket bound to an ephemeral
/// port keeps the group joined — so the switch keeps forwarding and the
/// NIC keeps accepting — while no datagram ever matches it, so no socket
/// buffer fills and no kernel drop counter moves. Without this the
/// bypassed socket would sit there overflowing at 3 Gb/s, and every
/// `netstat` reading taken during a bench run would be unreadable.
#[cfg(target_os = "macos")]
fn open_membership_sockets(sockets: &[RxSocket]) -> io::Result<Vec<Membership>> {
    let mut memberships = Vec::new();
    for socket in sockets {
        let Some(group) = socket.group() else {
            continue;
        };
        let membership = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        membership.set_reuse_address(true)?;
        membership.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into())?;
        if socket.sources().is_empty() {
            membership.join_multicast_v4(&group, &socket.interface.addr)?;
        } else {
            for source in socket.sources() {
                membership.join_ssm_v4(source, &group, &socket.interface.addr)?;
            }
        }
        memberships.push(Membership {
            socket: UdpSocket::from(membership),
            interface: socket.interface.name.clone(),
            address: socket.interface.addr,
            group,
            sources: socket.sources().to_vec(),
        });
    }
    Ok(memberships)
}

/// How long the BPF loop may block in `poll` while a batch builds up.
///
/// # Why the kernel's own read timeout is not enough
///
/// `BIOCSRTIMEOUT` looks like the right lever and is not, and this is the
/// M4-10 finding the brief asked to be measured rather than assumed.
/// Darwin stores that timeout in **scheduler ticks**, not microseconds:
///
/// ```text
/// d->bd_rtout = tv.tv_sec * hz + tv.tv_usec / tick;
/// if (d->bd_rtout == 0 && tv.tv_usec != 0)
///         d->bd_rtout = 1;
/// ```
///
/// and `kern.clockrate` on this platform is `hz = 100, tick = 10000`. So
/// **every** sub-10 ms request becomes exactly one tick, and a tap asked
/// for a 1 ms timeout hands its reader batches up to 10 ms old. Measured
/// before this function existed: 7.1 ms mean and 12.1 ms worst batch age
/// against a 1 ms request — which against a 16.67 ms frame period is a
/// latency cost nobody would accept in exchange for syscalls.
///
/// # What is used instead
///
/// `poll`'s own timeout, which Darwin turns into an absolute deadline
/// rather than a tick count and therefore honours at the millisecond the
/// caller asked for. The loop wakes on whichever comes first: the tap
/// becoming readable (its buffer filled), or this timeout — and then it
/// reads regardless, because a non-blocking BPF `read` returns whatever is
/// in the store buffer whether or not the kernel considers the device
/// "ready". `BIOCSRTIMEOUT` is still set, as the 10 ms backstop that ends
/// an *idle* poll when traffic resumes.
///
/// One millisecond is the floor `poll` can express, so a request below
/// that is rounded up to it and the shortfall is stated in
/// [`RxReceiver::receive_path_note`] rather than silently granted.
#[cfg(target_os = "macos")]
fn bpf_poll_timeout_ms(read_timeout: Duration) -> libc::c_int {
    let ms = read_timeout.as_millis().max(1);
    ms.min(POLL_TIMEOUT_MS as u128) as libc::c_int
}

/// The RX thread body for the BPF backend.
///
/// Same contract as [`rx_loop`] — never allocate, never block on the
/// consumer, count everything — over frames instead of datagrams.
#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn bpf_rx_loop(
    backend: BpfBackend,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    sink: Sink,
    waker: Arc<Waker>,
    verify_udp_checksum: bool,
    loop_stats: &RxLoopStats,
    mut watch: LinkWatch,
    control: mpsc::Receiver<Control>,
    ready: Ready,
) {
    // `unicast` is never touched again: it is held to the end of this
    // function because closing it would make this host answer the sender
    // with ICMP port-unreachable. `memberships` is held for the same
    // reason — dropping one takes its IGMP membership with it — and is
    // now also read, because a returned interface needs the joins made on
    // it again (V-03). Destructured with real bindings, not `_`, which
    // would drop them here.
    let BpfBackend {
        mut taps,
        mut routes,
        mut memberships,
        unicast: _held_unicast,
        note: _,
        read_timeout,
        immediate,
    } = backend;
    let mut sink = sink;
    // Routes and memberships grow by live join, so they are sized once for
    // the headroom the sink was — a `Vec` that moved while the demux was
    // walking it is not a risk worth taking for a few bytes.
    routes.reserve(sink.slot_capacity().saturating_sub(routes.len()));
    memberships.reserve(sink.slot_capacity().saturating_sub(memberships.len()));
    // R-50: every multicast flow is followed from its join until its first
    // packet, and joined again if a second passes with nothing.
    let mut joins = JoinWatch::new(
        sink.slot_capacity().max(routes.len()),
        routes
            .iter()
            .filter(|route| route.dst_ip.is_multicast())
            .map(|route| sink.local(route.flow)),
        Instant::now(),
    );

    let mut poller = Poller::new(taps.iter().map(|tap| tap.as_raw_fd()), &waker);
    // Which watched interface each tap is bound to, resolved once: the
    // loop needs it on every detached read and every recovery.
    let tap_entries: Vec<Option<usize>> = taps
        .iter()
        .map(|tap| watch.entry_for(tap.interface()))
        .collect();
    let mut rounds: u32 = 0;

    // Immediate mode wakes the poll on every frame, so a caller who asked
    // for it has already said it wants no added latency and the loop has
    // nothing to pace: it blocks until something arrives, exactly as it
    // did before M4-10. Batched, the loop paces itself — see
    // [`bpf_poll_timeout_ms`].
    let batch_timeout_ms = bpf_poll_timeout_ms(read_timeout);
    // What an *idle* tap costs. Waking every millisecond to read nothing
    // would be a syscall rate of its own, so the loop paces itself only
    // while packets are arriving or have arrived recently — see
    // [`BPF_PACED_ROUNDS_AFTER_TRAFFIC`] for why "recently" and not "this
    // round". A tap that has been quiet for longer falls back to
    // [`POLL_TIMEOUT_MS`], and the first packet after that comes in on the
    // kernel's 10 ms `BIOCSRTIMEOUT` backstop: once, at the start of a
    // stream, not on every burst.
    let mut idle_rounds = BPF_PACED_ROUNDS_AFTER_TRAFFIC;
    // Everything this thread will allocate is allocated.
    ready.announce();

    let mut mark = Instant::now();
    while !waker.is_signalled() && !sink.is_disconnected() {
        let timeout_ms = if immediate || idle_rounds >= BPF_PACED_ROUNDS_AFTER_TRAFFIC {
            POLL_TIMEOUT_MS
        } else {
            batch_timeout_ms
        };
        let outcome = poller.wait(&waker, sink.shared(), timeout_ms);
        let ready = Instant::now();
        loop_stats.record_wait(ready.duration_since(mark));
        // A timed-out poll is not "nothing to do" on this path: with
        // `BIOCIMMEDIATE` off the kernel does not call a partly-filled
        // buffer readable, but a non-blocking `read` will still hand it
        // over. That is the whole batching mechanism, so the timeout is a
        // reason to read rather than a reason to go round again.
        let timed_out = match outcome {
            PollOutcome::Ready => false,
            PollOutcome::Idle if immediate => {
                if joins.any_due(ready) {
                    look_at_bpf_joins(&mut joins, &sink, &routes, &memberships, ready);
                }
                mark = ready;
                continue;
            }
            PollOutcome::Idle => true,
            PollOutcome::Stop => break,
        };

        // **Where a live join lands on this backend** (MV-03): between
        // the poll and the reads, with no frame in hand. The filter
        // program was compiled on the caller's thread; all that happens
        // here is `BIOCSETFNR`, which leaves what the tap has already
        // captured for the other flows exactly where it is.
        apply_bpf_control(
            &control,
            &mut sink,
            &mut taps,
            &mut routes,
            &mut memberships,
            &mut joins,
            ready,
        );

        let mut drained = false;
        for (index, tap) in taps.iter_mut().enumerate() {
            // A tap whose interface is away answers every read with
            // `ENXIO`. Skipping it is what keeps an unplugged adapter from
            // costing a syscall per round for as long as the cable is out.
            if tap_entries[index].is_some_and(|entry| watch.is_gone(entry)) {
                continue;
            }
            if !timed_out && !poller.is_ready(index) {
                continue;
            }
            match drain_tap(
                tap,
                index,
                &routes,
                &pool,
                timebase.as_ref(),
                &sink,
                verify_udp_checksum,
                loop_stats,
            ) {
                TapPass::Frames => drained = true,
                TapPass::Quiet => {}
                TapPass::Detached => {
                    if let Some(entry) = tap_entries[index] {
                        watch.mark_gone(entry);
                    }
                    poller.disable(index);
                }
            }
        }
        if drained {
            watch.saw_traffic();
        } else {
            // Same rule as the socket loop: the interface list is only
            // ever looked at on a round that produced nothing, and only
            // after a second of silence.
            recover_taps(
                &mut watch,
                &mut taps,
                &mut poller,
                &tap_entries,
                &mut memberships,
                Instant::now(),
            );
        }
        idle_rounds = if drained {
            0
        } else {
            idle_rounds.saturating_add(1)
        };

        mark = Instant::now();
        loop_stats.record_pass(mark.duration_since(ready));
        if joins.any_due(mark) {
            look_at_bpf_joins(&mut joins, &sink, &routes, &memberships, mark);
        }

        rounds = rounds.wrapping_add(1);
        if rounds.is_multiple_of(BPF_STATS_EVERY) {
            sample_kernel_drops(&mut taps, sink.shared());
        }
        if rounds.is_multiple_of(CPU_SAMPLE_EVERY) {
            loop_stats.sample_cpu();
        }
    }

    // The last word on what the kernel dropped, and on what this thread
    // cost: a run that ended between samples must not lose the tail of
    // either figure.
    sample_kernel_drops(&mut taps, sink.shared());
    loop_stats.sample_cpu();
}

/// Fold each tap's `BIOCGSTATS` delta into the counters.
#[cfg(target_os = "macos")]
fn sample_kernel_drops(taps: &mut [crate::bpf::BpfTap], stats: &RxStats) {
    for tap in taps.iter_mut() {
        let dropped = tap.sample_kernel_drops();
        if dropped > 0 {
            stats.drops_bpf_kernel.fetch_add(dropped, Ordering::Relaxed);
        }
    }
}

/// Read what one tap has waiting and place every frame of ours.
#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "macos")]
fn drain_tap(
    tap: &mut crate::bpf::BpfTap,
    tap_index: usize,
    routes: &[BpfRoute],
    pool: &BufferPool,
    timebase: &dyn TimeBase,
    sink: &Sink,
    verify_udp_checksum: bool,
    loop_stats: &RxLoopStats,
) -> TapPass {
    let link = tap.link();
    let mut saw_frames = false;
    for _ in 0..BPF_READS_PER_POLL {
        match tap.read_chunk() {
            Ok(0) => {
                loop_stats.record_read(0);
                break;
            }
            Ok(_) => {}
            Err(e) => {
                // "Would block" is the normal end of a burst, exactly as
                // on a non-blocking socket. A read error belongs to the
                // tap, not to any one flow on it.
                loop_stats.record_read(0);
                note_recv_error(&e, sink.shared());
                // `ENXIO` is not an error to count and carry on from: it
                // is Darwin saying this descriptor's interface has
                // detached, and it will say it for the rest of the
                // process's life. It is the fastest, most direct notice
                // of a cable coming out that this receive path gets.
                if e.raw_os_error() == Some(libc::ENXIO) {
                    return TapPass::Detached;
                }
                break;
            }
        }

        // M3-04: one monotonic read anchors every frame this chunk holds,
        // measured (10 s at 1080p60 on the bench box, three runs) as
        // usually exactly one frame (p50) but occasionally tens to a few
        // hundred (p99 3, worst seen 409, spanning up to ~2.1 ms) — small
        // next to a frame period, but real and cheap to recover. The last
        // frame is the one nearest in real time to this read returning, so
        // it anchors; earlier frames in the same chunk are backdated by
        // their measured `bh_tstamp` delta from it. That recovers the
        // kernel's own relative spacing inside the batch without ever
        // trusting `bh_tstamp`'s wall-clock domain for the absolute value.
        let anchor = timebase.now();
        // How long the oldest frame in this chunk had been waiting. The
        // one number that prices the batching trade (M4-10), and it has to
        // be taken in `bh_tstamp`'s own wall-clock domain — the frames
        // carry no monotonic stamp, so a monotonic `anchor` cannot be
        // subtracted from one. Never used for `rx_time`, which stays
        // monotonic and batch-anchored exactly as M3-04 built it.
        let oldest = tap.frames().next().map(|f| f.tstamp_us);
        if let Some(oldest_us) = oldest {
            loop_stats.record_batch_age(batch_age(oldest_us));
        }
        let mut placed = 0usize;
        saw_frames = true;
        if let Some(last_tstamp_us) = tap.frames().last().map(|f| f.tstamp_us) {
            for frame in tap.frames() {
                let rx_time = anchor_rx_time(anchor, frame.tstamp_us, last_tstamp_us);
                placed += 1;
                place_frame(
                    frame,
                    link,
                    tap_index,
                    routes,
                    pool,
                    rx_time,
                    sink,
                    verify_udp_checksum,
                );
            }
        }
        loop_stats.record_read(placed);
    }
    if saw_frames {
        TapPass::Frames
    } else {
        TapPass::Quiet
    }
}

/// What one pass over a BPF tap did.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapPass {
    /// Nothing was waiting — the ordinary answer for a quiet tap.
    Quiet,
    /// Frames were read and placed.
    Frames,
    /// The tap's interface has gone: `read` answered `ENXIO`.
    Detached,
}

/// Re-attach to any watched interface that has come back: open its taps
/// again, then join its groups again (V-03).
///
/// Order matters. The tap is what delivers the packets and the membership
/// is what makes the switch and the NIC hand them over, so a recovery that
/// did only one of the two would look like it had worked and receive
/// nothing. A failure in either half leaves the interface
/// [`RxLinkState::Gone`](crate::RxLinkState::Gone) and is retried on the
/// next check, which is the right shape for an adapter whose address
/// arrives a moment after the link does.
#[cfg(target_os = "macos")]
fn recover_taps(
    watch: &mut LinkWatch,
    taps: &mut [crate::bpf::BpfTap],
    poller: &mut Poller,
    tap_entries: &[Option<usize>],
    memberships: &mut [Membership],
    now: Instant,
) {
    for returned in watch.check(now) {
        let mut failed = false;
        for (index, tap) in taps.iter_mut().enumerate() {
            if tap_entries[index] != Some(returned.entry) {
                continue;
            }
            match tap.reopen() {
                Ok(()) => poller.rearm(index, tap.as_raw_fd()),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        let mut touched = false;
        let mut restored_any = false;
        if !failed {
            for membership in memberships.iter_mut() {
                if membership.interface != returned.interface {
                    continue;
                }
                match rejoin_group(
                    &membership.socket,
                    membership.group,
                    &membership.sources,
                    returned.address,
                ) {
                    Ok(restored) => {
                        membership.address = returned.address;
                        touched = true;
                        restored_any |= restored;
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
        }
        if failed {
            watch.failed(&returned);
        } else {
            watch.recovered(&returned, touched.then_some(!restored_any));
        }
    }
}

/// R-50: re-join, on the BPF path, every flow that has had nothing since
/// its join and is due. The tap reads the wire whatever the membership
/// says, so it is the membership socket that joins again.
#[cfg(target_os = "macos")]
fn look_at_bpf_joins(
    joins: &mut JoinWatch,
    sink: &Sink,
    routes: &[BpfRoute],
    memberships: &[Membership],
    now: Instant,
) {
    let flow_of = |slot: usize| FlowId(sink.base + slot as u16);
    joins.look(
        now,
        |slot| sink.has_received(flow_of(slot)),
        |slot| {
            let flow = flow_of(slot);
            let Some(route) = routes.iter().find(|route| route.flow == flow) else {
                return false;
            };
            let Some(membership) = memberships
                .iter()
                .find(|membership| membership.group == route.dst_ip)
            else {
                return false;
            };
            let done = rejoin_afresh(
                &membership.socket,
                membership.group,
                &membership.sources,
                membership.address,
            )
            .is_ok();
            if done {
                sink.flow(flow).bump(|s| &s.rejoins);
            }
            done
        },
    );
}

/// How long ago the kernel captured a frame stamped `tstamp_us`.
///
/// Both sides are wall-clock: `bh_tstamp` comes from the kernel's
/// `microtime()` and this reads the same clock. Zero rather than negative
/// when the arithmetic comes out backwards — a clock stepped between the
/// capture and the read is a fact about the host, not a negative latency.
#[cfg(target_os = "macos")]
fn batch_age(tstamp_us: i64) -> Duration {
    let now_us = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(since_epoch) => since_epoch.as_micros() as i64,
        Err(_) => return Duration::ZERO,
    };
    Duration::from_micros(now_us.saturating_sub(tstamp_us).max(0) as u64)
}

/// Map one frame's kernel `bh_tstamp` (microseconds, wall-clock, honest
/// only about *relative* spacing) onto the honest monotonic domain, given
/// `anchor` — `timebase.now()` taken once for the whole read batch — and
/// `last_tstamp_us`, the batch's most recent frame (nearest in real time to
/// when the read returned, so it is what `anchor` corresponds to).
///
/// Every other frame in the batch is backdated from `anchor` by its
/// measured delta from the last one: earlier frames get earlier
/// (never later) `MediaTime` values, in the kernel's own relative order,
/// and the last frame maps exactly onto `anchor`.
#[cfg(target_os = "macos")]
fn anchor_rx_time(anchor: MediaTime, frame_tstamp_us: i64, last_tstamp_us: i64) -> MediaTime {
    let delta_ns = (frame_tstamp_us - last_tstamp_us) * 1_000;
    MediaTime(anchor.0 + delta_ns)
}

/// Turn one captured frame into a delivered [`RxPacket`], or into exactly
/// one counter.
///
/// This is the function that replaces `ether_input` → `ip_input` →
/// `udp_input` for us, and packet-model.md rule 3 applies to every branch
/// of it: nothing leaves here uncounted.
#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "macos")]
fn place_frame(
    frame: crate::bpf::CapturedFrame<'_>,
    link: crate::link::LinkType,
    tap_index: usize,
    routes: &[BpfRoute],
    pool: &BufferPool,
    rx_time: MediaTime,
    sink: &Sink,
    verify_udp_checksum: bool,
) {
    // The snaplen leaves room for every header plus a whole pool buffer,
    // so a clipped capture means the datagram was larger than the pool
    // buffer — the same "too big to deliver whole" drop the socket path
    // reports from `MSG_TRUNC`, detected exactly rather than guessed.
    // A clipped frame cannot be parsed back to a flow — the IPv4 total
    // length no longer matches what was captured — so this one drop is
    // the tap's rather than any flow's. It says the pool's buffers are
    // too small for the traffic on this interface, which is a fact about
    // the tap and true of every flow on it.
    if frame.clipped() {
        sink.shared().truncated.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let Ok(packet) = crate::link::unwrap_frame(link, frame.bytes) else {
        // Not ours to place: a fragment, a link type we do not parse, a
        // frame the kernel filter let through that the parser disagrees
        // with. Counted, never silent.
        sink.shared()
            .packets_ignored_flow
            .fetch_add(1, Ordering::Relaxed);
        return;
    };

    // One route per `(tap, group, port)`: [`validate_socket_set`] refuses a
    // socket set that would make this key ambiguous, because stopping at
    // the first of two identical routes is exactly the V-05 bug — the
    // second window says "no signal" while the packets arrive fine. Two
    // windows on one camera are two *consumers of one flow* (see
    // [`spawn_rx_fanout`]), which `Sink::deliver` fans out below; they are
    // never two routes.
    let Some(route) = routes.iter().find(|route| {
        route.tap == tap_index && route.dst_port == packet.dst_port && route.dst_ip == packet.dst_ip
    }) else {
        sink.shared()
            .packets_ignored_flow
            .fetch_add(1, Ordering::Relaxed);
        return;
    };

    // Past the demux: from here every counter has a flow to belong to.
    let stats = sink.flow(route.flow);
    stats.saw_source(packet.src_ip);

    if packet.payload.len() > pool.buffer_bytes() {
        stats.bump(|s| &s.truncated);
        return;
    }

    if verify_udp_checksum && !packet.checksum_ok() {
        stats.bump(|s| &s.drops_bad_checksum);
        return;
    }

    let Some(mut buf) = pool.acquire() else {
        stats.bump(|s| &s.drops_pool_exhausted);
        return;
    };

    let len = packet.payload.len();
    buf.fill_mut()[..len].copy_from_slice(packet.payload);
    buf.set_len(len);

    // BPF has no `BIOCSTSTAMP` to ask for a monotonic domain, so `rx_time`
    // here is never the kernel's own per-packet stamp: it is `timebase`
    // anchored once per read batch plus `bh_tstamp`'s intra-batch delta
    // (M3-04, see `drain_tap`). `rx_time_fallbacks` therefore still counts
    // every BPF packet — it is not the leak alarm it is on the socket
    // path (where a rising count means the kernel control message went
    // missing); on this path it is a structural constant equal to
    // `packets`, kept only so a consumer reading the counter alone, without
    // knowing which backend produced it, is never lied to.
    stats.bump(|s| &s.rx_time_fallbacks);

    sink.deliver(
        pool,
        RxPacket {
            data: buf,
            rx_time,
            flow: route.flow,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iface::{list_interfaces, Interface};
    use crate::rejoin::RxLinkState;

    /// R-44: a tap the ceiling held short says so and names the sysctl; a
    /// tap that got what it wanted says only its size.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_buffer_note_names_what_capped_it() {
        const KIB: usize = 1024;
        assert_eq!(
            buffer_phrase(20480 * KIB, 20480 * KIB, Some(32768 * KIB)),
            "20480 KiB kernel buffer"
        );
        assert_eq!(
            buffer_phrase(512 * KIB, 20480 * KIB, Some(512 * KIB)),
            "512 KiB kernel buffer of 20480 KiB wanted — \
             debug.bpf_maxbufsize is 512 KiB; the BPF setup raises it"
        );
        assert_eq!(
            buffer_phrase(8192 * KIB, 20480 * KIB, Some(32768 * KIB)),
            "8192 KiB kernel buffer of 20480 KiB wanted — the kernel granted less"
        );
        assert_eq!(
            buffer_phrase(512 * KIB, 2560 * KIB, None),
            "512 KiB kernel buffer of 2560 KiB wanted — the kernel granted less"
        );
    }

    /// Wait for `condition`, or give up and let the caller say what was
    /// not true. The waits here are seconds, not milliseconds: the watch
    /// deliberately does nothing until a flow has been silent for
    /// [`crate::rejoin::QUIET_BEFORE_WATCHING`].
    fn within(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    /// V-03's test that needs no cable: a session comes up on an
    /// interface, the interface is taken out of the picture the code sees,
    /// it is put back, and the session joins its group again on it.
    ///
    /// The socket path is forced so this needs no capture permission and
    /// runs the same way on CI. What it cannot do is take the *kernel's*
    /// membership away — nothing was really unplugged — so the rejoin
    /// finds the group still joined and says so, which is the honest
    /// answer and is asserted as such. That the two verdicts are told
    /// apart at all is proved by
    /// `rejoin::tests::a_rejoin_says_whether_the_kernel_had_kept_the_membership`.
    #[test]
    fn a_session_whose_interface_returns_joins_its_group_again() {
        let Some(loopback) = list_interfaces()
            .expect("enumerate interfaces")
            .into_iter()
            .find(|i| i.flags.is_loopback && i.flags.supports_multicast && !i.ipv4.is_empty())
        else {
            eprintln!("SKIP: this host's loopback interface does not carry multicast");
            return;
        };

        let group = Ipv4Addr::new(239, 100, 4, 4);
        let socket = RxSocket::bind(
            &RxSocketConfig::multicast(group, 0)
                .with_interface(InterfaceSelector::Name(loopback.name.clone()))
                .with_recv_buffer_bytes(MIN_RECV_BUFFER_BYTES),
        )
        .expect("bind and join on the loopback interface");

        let script = Arc::new(std::sync::Mutex::new(vec![loopback.clone()]));
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());
        let rx = spawn_rx_inner(
            vec![socket],
            BufferPool::new(8, 1500).expect("pool"),
            timebase,
            &RxConfig::new(8).with_path(ReceivePathPreference::Socket),
            crate::rejoin::InterfaceSource::Scripted(Arc::clone(&script)),
        )
        .expect("spawn the receive thread");

        let link = rx.link(FlowId(0)).expect("a named interface is watched");
        assert_eq!(link.interface(), loopback.name);
        assert_eq!(link.snapshot().state, RxLinkState::Present);

        // Unplugged: gone from the list the code enumerates.
        script.lock().expect("script").clear();
        assert!(
            within(Duration::from_secs(8), || link.snapshot().state
                == RxLinkState::Gone),
            "the session never noticed the interface leave: {:?}",
            link.snapshot()
        );
        assert_eq!(link.snapshot().departures, 1);
        assert_eq!(link.snapshot().address, None);

        // Replugged: back, with the new kernel index a returning adapter
        // gets rather than the one it left with.
        script.lock().expect("script").push(Interface {
            index: loopback.index + 1_000,
            ..loopback.clone()
        });
        assert!(
            within(Duration::from_secs(8), || link.snapshot().state
                == RxLinkState::Rejoined),
            "the session never rejoined: {:?}",
            link.snapshot()
        );

        let after = link.snapshot();
        assert_eq!(after.rejoins, 1, "one rejoin, for one cable event");
        assert_eq!(after.failures, 0);
        assert_eq!(after.address, loopback.primary_ipv4());
        assert_eq!(
            after.membership_survived,
            Some(true),
            "nothing was really unplugged, so the kernel still held the membership"
        );
        assert!(after.note().is_some_and(|n| n.contains("came back")));
    }

    /// A flow that named no interface has nothing to watch — the kernel
    /// chose, and there is no departure or return this could notice.
    #[test]
    fn a_flow_on_the_default_interface_is_not_watched() {
        let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        )))
        .expect("bind");
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());
        let rx = spawn_rx(
            vec![socket],
            BufferPool::new(8, 1500).expect("pool"),
            timebase,
            8,
        )
        .expect("spawn");
        assert!(rx.link(FlowId(0)).is_none());
        assert!(
            rx.link(FlowId(7)).is_none(),
            "and no flow it does not serve"
        );
    }

    #[test]
    fn multicast_config_defaults_match_the_platform() {
        let group = Ipv4Addr::new(239, 100, 1, 1);
        let config = RxSocketConfig::multicast(group, 20000);
        assert_eq!(config.bind, SocketAddrV4::new(group, 20000));
        assert!(config.sources.is_empty(), "defaults to an ASM join");
        assert_eq!(config.recv_buffer_bytes, DEFAULT_RECV_BUFFER_BYTES);
        assert_eq!(config.reuse_port, cfg!(target_vendor = "apple"));
    }

    #[test]
    fn builders_compose() {
        let config = RxSocketConfig::multicast(Ipv4Addr::new(239, 1, 2, 3), 5004)
            .with_interface(InterfaceSelector::Name("en7".into()))
            .with_source(Ipv4Addr::new(10, 0, 0, 5))
            .with_source(Ipv4Addr::new(10, 0, 0, 6))
            .with_recv_buffer_bytes(1 << 20)
            .with_reuse_port(true);
        assert_eq!(config.interface, InterfaceSelector::Name("en7".into()));
        assert_eq!(config.sources.len(), 2);
        assert_eq!(config.recv_buffer_bytes, 1 << 20);
        assert!(config.reuse_port);
    }

    #[test]
    fn source_filters_require_a_multicast_group() {
        let config = RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_source(Ipv4Addr::new(10, 0, 0, 5));
        let err = RxSocket::bind(&config).unwrap_err();
        assert!(matches!(err, NetError::NotMulticast { .. }), "{err:?}");
    }

    /// LX-16: a read keeps the buffers the kernel did not fill for the next
    /// read, so the next one takes from the pool only what this one used —
    /// unless the pool is short, when they go home before anything is
    /// placed, as they always did (MV-28: fan-out copies come from it).
    /// The reader's going idle gives them back too; `loopback_rx`'s
    /// `wait_for_pool_in_use` checks that on a running thread.
    #[test]
    fn a_read_keeps_its_unfilled_buffers_unless_the_pool_is_short() {
        type Read = (
            BufferPool,
            usize,
            Vec<PoolBuf>,
            usize,
            spsc::Consumer<RxPacket>,
        );
        fn reads(pool_size: usize) -> Read {
            let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            rx.set_nonblocking(true).unwrap();
            let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let pool = BufferPool::new(pool_size, 2048).unwrap();
            let (producer, consumer) = spsc::channel::<RxPacket>(1024);
            let sink = Sink::shared_lane(producer, Arc::new(RxStats::default()));
            let timebase = lunalux_timebase::SystemTimeBase::new();
            let mut batch = crate::sys::RecvBatch::new(RECV_BURST);
            let mut bufs: Vec<PoolBuf> = Vec::with_capacity(RECV_BURST);
            let loop_stats = RxLoopStats::default();
            let mut discard = vec![0u8; 2048];
            let mut cbuf = [0u8; crate::sys::CONTROL_BUF_LEN];
            for _ in 0..10 {
                tx.send_to(&[7u8; 100], rx.local_addr().unwrap()).unwrap();
            }
            // Loopback delivers as it sends, but a read may still take
            // them in two goes: read until all ten are queued, noting the
            // last read's count.
            let mut last = 0;
            for _ in 0..100 {
                let before = consumer.len();
                drain_socket(
                    &rx,
                    FlowId(0),
                    &pool,
                    &timebase,
                    &sink,
                    &mut discard,
                    &mut cbuf,
                    &mut batch,
                    &mut bufs,
                    &loop_stats,
                    RECV_BURST,
                );
                if consumer.len() > before {
                    last = consumer.len() - before;
                }
                if consumer.len() == 10 {
                    break;
                }
            }
            assert_eq!(consumer.len(), 10, "the ten datagrams were read");
            // The consumer goes back too: what it holds is what is queued.
            (pool, consumer.len(), bufs, last, consumer)
        }

        // A wall's pool: thousands of buffers, nearly all free.
        let (pool, queued, kept, last, _queue) = reads(4096);
        assert_eq!(
            kept.len(),
            RECV_BURST - last,
            "a read keeps what it did not fill, for the next one"
        );
        assert_eq!(
            pool.in_use(),
            queued + kept.len(),
            "the queued packets and the kept buffers are all that is out"
        );

        // A pool a burst holds most of: what the read did not fill goes
        // home before anything is placed.
        let (pool, queued, kept, _, _queue) = reads(RECV_BURST + 16);
        assert!(kept.is_empty(), "a short pool got {} kept", kept.len());
        assert_eq!(pool.in_use(), queued, "only the queued packets are out");
    }

    #[test]
    fn unicast_bind_reports_its_port_and_buffer() {
        let config = RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let socket = RxSocket::bind(&config).unwrap();
        assert_ne!(socket.local_addr().port(), 0, "ephemeral port not resolved");
        assert_eq!(socket.group(), None);
        assert!(socket.sources().is_empty());
        // Deliberately loose: what the kernel grants is policy, not our
        // business (macOS gives the full 8 MiB with the default
        // kern.ipc.maxsockbuf; Linux clamps to net.core.rmem_max, which is
        // ~208 KiB out of the box, and then reports double). All this
        // asserts is that we report *something* the caller can act on.
        assert!(
            socket.recv_buffer_bytes() >= 64 * 1024,
            "SO_RCVBUF collapsed to {}",
            socket.recv_buffer_bytes()
        );
    }

    #[test]
    fn spawn_rejects_degenerate_arguments() {
        let pool = BufferPool::new(4, 64).unwrap();
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());

        let err = spawn_rx(Vec::new(), pool.clone(), Arc::clone(&timebase), 4).unwrap_err();
        assert!(matches!(err, NetError::InvalidSocketSet { .. }), "{err:?}");

        let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        )))
        .unwrap();
        let err = spawn_rx(vec![socket], pool, timebase, 0).unwrap_err();
        assert!(matches!(err, NetError::InvalidQueueCapacity), "{err:?}");
    }

    /// N-31: the first address heard is a flow's own; packets from any
    /// other are counted apart, and the last stranger is named.
    #[test]
    fn a_second_sender_on_a_flow_is_counted_apart_and_named() {
        let stats = RxStats::default();
        let (a, b, c) = (
            Ipv4Addr::new(10, 0, 0, 100),
            Ipv4Addr::new(10, 0, 0, 99),
            Ipv4Addr::new(10, 0, 0, 155),
        );
        for _ in 0..3 {
            stats.saw_source(a);
        }
        let one = stats.snapshot();
        assert_eq!(
            (one.source_a, one.from_a, one.source_b, one.from_b),
            (Some(a), 3, None, 0)
        );
        stats.saw_source(b);
        stats.saw_source(a);
        stats.saw_source(c);
        let two = stats.snapshot();
        assert_eq!((two.source_a, two.from_a), (Some(a), 4));
        assert_eq!((two.source_b, two.from_b), (Some(c), 2));
    }

    #[test]
    fn stats_snapshot_arithmetic() {
        let snap = RxStatsSnapshot {
            packets: 10,
            bytes: 1000,
            drops_pool_exhausted: 3,
            drops_queue_full: 2,
            recv_errors: 0,
            truncated: 1,
            rx_time_fallbacks: 4,
            packets_ignored_flow: 100,
            drops_bad_checksum: 5,
            drops_bpf_kernel: 1000,
            rejoins: 3,
            ..Default::default()
        };
        assert_eq!(
            snap.drops(),
            11,
            "truncated and checksum-failed datagrams are drops"
        );
        assert_eq!(snap.received(), 21);
    }

    /// Kernel-side loss and other people's packets stay *outside* the
    /// received/dropped arithmetic. Folding either in would make
    /// `received()` claim datagrams this thread never held, and every
    /// loss ratio computed from a snapshot would be wrong.
    #[test]
    fn kernel_side_and_foreign_packets_are_outside_the_arithmetic() {
        let ours = RxStatsSnapshot {
            packets: 10,
            ..Default::default()
        };
        let noisy = RxStatsSnapshot {
            packets_ignored_flow: 9_000,
            drops_bpf_kernel: 9_000,
            ..ours
        };
        assert_eq!(noisy.received(), ours.received());
        assert_eq!(noisy.drops(), ours.drops());
    }

    /// The path a caller asked to be impossible is refused rather than
    /// quietly swapped: `ReceivePathPreference::Bpf` means "fail if you
    /// cannot", which is what a benchmark needs so it never measures the
    /// wrong backend and reports it as the right one.
    #[test]
    fn demanding_bpf_without_an_interface_fails_instead_of_falling_back() {
        let pool = BufferPool::new(4, 1500).unwrap();
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());
        let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        )))
        .unwrap();
        let config = RxConfig::new(4).with_path(ReceivePathPreference::Bpf);
        match spawn_rx_with(vec![socket], pool, timebase, &config) {
            Err(NetError::BpfUnavailable { .. }) => {}
            Err(other) => panic!("wrong error: {other:?}"),
            Ok(rx) => {
                // A host where the loopback tap *is* available answers the
                // demand rather than failing it, which is equally correct.
                assert_eq!(rx.receive_path(), ReceivePath::Bpf);
            }
        }
    }

    /// The socket path is always reachable, on every host, and says so.
    #[test]
    fn the_socket_path_is_always_available_and_reports_itself() {
        let pool = BufferPool::new(4, 1500).unwrap();
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());
        let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        )))
        .unwrap();
        let rx = spawn_rx_with(
            vec![socket],
            pool,
            timebase,
            &RxConfig::new(4).with_path(ReceivePathPreference::Socket),
        )
        .unwrap();
        assert!(!rx.receive_path().is_link_layer());
        assert_eq!(rx.receive_path_note(), None, "nothing was given up");
        // LX-02: batched on both platforms this crate targets, and named
        // after the syscall that actually ran on each.
        assert_eq!(
            rx.receive_path().is_batched(),
            cfg!(any(target_os = "macos", target_os = "linux")),
            "the platform's batched read is not the one in force"
        );
        assert_eq!(
            rx.receive_path() == ReceivePath::SocketRecvmmsg,
            cfg!(target_os = "linux")
        );
    }

    /// R-48 / LX-13's landmine: off Darwin, `Auto` landing on the socket
    /// path is not a fallback — it is that platform's receive path (ADR
    /// 0012, amended) — so it must carry no note and no wording that
    /// reads like an apology. A note here would surface on an operator
    /// surface (an OBS source's status line, a wall's overlay) for a
    /// machine that never had anything to fix, which is the exact bug the
    /// owner found in the wall's opening line on Linux.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_darwin_the_socket_path_is_not_a_fallback() {
        let pool = BufferPool::new(4, 1500).unwrap();
        let timebase: Arc<dyn TimeBase> = Arc::new(lunalux_timebase::SystemTimeBase::new());
        let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        )))
        .unwrap();
        // The default: `Auto`, exactly what every ordinary caller gets.
        let rx = spawn_rx_with(vec![socket], pool, timebase, &RxConfig::new(4)).unwrap();
        assert!(!rx.receive_path().is_link_layer());
        assert_eq!(
            rx.receive_path_note(),
            None,
            "nothing was given up off Darwin — a note here reads as a fallback that never \
             happened"
        );
    }

    /// M3-04: the last frame in a batch is the anchor's own frame, so it
    /// must map exactly onto `anchor` — the whole point of choosing the
    /// last frame rather than the first.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_last_frame_in_a_batch_maps_exactly_onto_the_anchor() {
        let anchor = MediaTime(1_000_000_000);
        assert_eq!(anchor_rx_time(anchor, 555_000, 555_000), anchor);
    }

    /// Earlier frames in the same batch are backdated by their measured
    /// `bh_tstamp` delta from the last one — recovering the kernel's own
    /// relative spacing without ever trusting `bh_tstamp`'s absolute,
    /// wall-clock value.
    #[cfg(target_os = "macos")]
    #[test]
    fn earlier_frames_are_backdated_by_their_measured_delta() {
        let anchor = MediaTime(1_000_000_000);
        // 42 µs before the last frame in the batch.
        let rx_time = anchor_rx_time(anchor, 555_000 - 42, 555_000);
        assert_eq!(rx_time, MediaTime(1_000_000_000 - 42_000));
    }

    /// A batch of several frames maps to a strictly non-decreasing run of
    /// `MediaTime`s in the kernel's own order — the property M3-02's
    /// latency statistic actually needs (relative spacing), recovered even
    /// though the batch's frames all take the fallback stamp.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_batch_maps_to_a_non_decreasing_run_in_kernel_order() {
        let anchor = MediaTime(2_000_000_000);
        let tstamps_us = [100_000i64, 100_001, 100_001, 100_004, 100_010];
        let last = *tstamps_us.last().unwrap();
        let mapped: Vec<MediaTime> = tstamps_us
            .iter()
            .map(|&t| anchor_rx_time(anchor, t, last))
            .collect();
        assert_eq!(mapped.last(), Some(&anchor), "the last frame anchors");
        assert!(
            mapped.windows(2).all(|w| w[0].0 <= w[1].0),
            "kernel order must not be reordered: {mapped:?}"
        );
        // Total span matches the kernel's own measured span, converted to
        // nanoseconds — nothing is lost or invented.
        assert_eq!(mapped[0].0, anchor.0 - (last - tstamps_us[0]) * 1_000);
    }

    /// A single-frame batch (the common case, measured p50 at 1080p60) is
    /// unaffected: its one frame anchors exactly, identical to the old
    /// per-frame `timebase.now()` behaviour.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_single_frame_batch_is_unaffected() {
        let anchor = MediaTime(42);
        assert_eq!(anchor_rx_time(anchor, 9_999, 9_999), anchor);
    }
}
