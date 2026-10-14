//! The transmit path: bounded queue → paced TX thread → configured socket.
//!
//! ```text
//!   TxSocketConfig ──open──▶ TxSocket ─┐
//!   BufferPool ──────────────────────┐ │
//!   Arc<dyn TimeBase> ───────────────┼─┴─▶ spawn_tx ─▶ TxSender
//!                                    │                    │ try_send(TxPacket)
//!                                    │                    ▼
//!                                    └──────────▶ SPSC ─▶ TX thread ─▶ send(2)
//!                                                            │
//!                                                            └─▶ TxStats
//! ```
//!
//! The mirror of [`crate::rx`], and the same three rules: no async, no
//! locks, no allocation once the pool is built. What is new here is *when*
//! a packet leaves.
//!
//! # Burst pacing, not packet pacing (ADR 0008/0009)
//!
//! A 1080p59.94 sender emits ~259k packets a second — one every ~3.9 µs.
//! research/01 measured that no macOS timer can wake a thread on that
//! cadence: sleeping misses by about half the interval, and spinning costs
//! a saturated core per stream and still gets preempted. So this sender
//! does what ADR 0008 decided it would: the TX thread wakes on **burst
//! boundaries** — one every [`DEFAULT_BURST_PERIOD_NS`] by default — and
//! emits every packet due before the next boundary back-to-back. Spacing
//! *within* a burst is the NIC's business, deliberately (ADR 0008
//! clause 3).
//!
//! The burst period is the knob, and its trade is documented rather than
//! guessed: research/02 measured ~5% of a core at 500 µs–1 ms boundaries,
//! ~23% at 100 µs, ~49% at 50 µs, all at the same precision. **The floor is
//! a CPU budget, not a scheduler limit** — the kernel validates only
//! `50 µs ≤ computation ≤ 50 ms`, never the period.
//!
//! # What this sender claims, and what it does not
//!
//! ADR 0008 clause 4, restated here because this is the code it governs:
//! **strict ST 2110-21 narrow-sender conformance is not reachable in
//! software on macOS**, measured, and nothing in this module pretends
//! otherwise. LunaLux is an IPMX-style asynchronous sender (ADR 0006/0010)
//! — a free-running clock, honestly declared, with the receiver adapting.
//! An SDP written for a flow this module sends may say `TP=2110TPW`; it
//! must never say `TP=2110TPN`.
//!
//! The honest half of that promise is the counting.
//! [`TxStatsSnapshot::packets_late`] says how often a packet left after the
//! time it was asked to leave, and [`TxPacerSnapshot`] says how well the
//! thread held its boundaries and what it cost — the sender-side reading of
//! "report quality, don't fake it".
//!
//! # A host that sends and receives the same group
//!
//! Two platform behaviours are worth knowing before pointing a receiver at
//! your own sender:
//!
//! - `IP_MULTICAST_LOOP` (this module's
//!   [`TxSocketConfig::multicast_loop`], [`DEFAULT_MULTICAST_LOOP`]: on
//!   for Linux, off elsewhere) decides whether the *IP stack* delivers a
//!   copy of a locally-originated multicast datagram back to sockets on
//!   this host.
//! - A **BPF tap does not care** (M2-09): `BIOCSSEESENT` defaults to on, so
//!   a tap sees frames this host sent, loopback option or not. A host
//!   running [`ReceivePath::Bpf`](crate::ReceivePath) on the same group it
//!   is sending will therefore receive its own packets — and, because
//!   a locally-originated frame is tapped *before* the checksum is
//!   computed, with a zero UDP checksum. Documented, not solved: filtering
//!   our own frames back out would need the tap to know the sender's
//!   source address, which is a session-level fact this crate does not
//!   have.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use lunalux_timebase::{MediaTime, TimeBase};
use socket2::{Domain, Protocol, Socket, Type};

use crate::error::NetError;
use crate::iface::{InterfaceSelector, ResolvedInterface};
use crate::pacer::BurstPacer;
use crate::packet::{FlowId, TxPacket};
use crate::pool::{BufferPool, PoolBuf};
use crate::spsc;
use crate::sys::{self, SendBatch, ThreadReservation, SEND_BATCH};

/// Default burst period: ADR 0008's default, unchanged by ADR 0009's
/// amendment.
///
/// research/02 measured this boundary held to p99 ≈ 166 ns for ~5% of one
/// core. Shorter periods are legal and smoother and cost CPU in proportion
/// (~23% at 100 µs); longer ones are cheaper and burstier. Nothing in the
/// kernel constrains this number — see [`TxConfig::with_burst_period_ns`].
pub const DEFAULT_BURST_PERIOD_NS: u64 = 1_000_000;

/// Default spin margin: how much of each wait is busy-waited rather than
/// slept.
///
/// This is what buys the precision. `mach_wait_until` returns *near* its
/// deadline, tens of microseconds late under load; the margin must cover
/// that overshoot or the spin never runs and the boundary is only as good
/// as the sleep. It is also the pacer's whole idle cost — 50 µs of every
/// 1 ms is 5% of a core, which is exactly the figure research/02 measured
/// for this configuration.
pub const DEFAULT_SPIN_MARGIN_NS: u64 = 50_000;

/// Default `SO_SNDBUF` request, sized like the receive side: a 1080p59.94
/// flow is ~3 Gb/s, so 8 MiB is ~20 ms of slack against a scheduling
/// hiccup on the *kernel's* side of the socket. Kernels cap this hard —
/// read [`TxSocket::send_buffer_bytes`] for what was granted.
pub const DEFAULT_SEND_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Below this, a large-buffer request has failed so badly that we stop
/// halving and keep whatever default the kernel gave us.
const MIN_SEND_BUFFER_BYTES: usize = 256 * 1024;

/// Default multicast TTL.
///
/// Not 1 (the IP default), which confines a flow to the local link and is
/// a genuinely confusing failure when a receiver one router away sees
/// nothing; not 255 either. 64 is the ordinary unicast default and what
/// 2110 senders on a routed media network want.
pub const DEFAULT_MULTICAST_TTL: u32 = 64;

/// Whether a sender loops its multicast back to this host by default
/// (`IP_MULTICAST_LOOP`): **on for Linux, off elsewhere** (LX-13).
///
/// On Linux the socket path is the receive path, and with the loop off a
/// wall on the-brain showed nothing of the-brain's own pattern (LX-11
/// finding 2): 0 packets, where the same probe with the loop on received
/// every frame. A Mac already hears itself — its BPF tap sees the frames
/// it sends — so on Darwin the default stays off and nothing changes.
///
/// **The cost is the local receiver's, paid on the sender's core.** Linux
/// delivers the looped copy inside the send call, so while something on
/// this host has joined the group the sender does that receive work too:
/// measured on the-brain, a 1080p60 pattern went from 0.7 % of packets
/// late to ~25 % late for as long as a local probe watched it. The kernel
/// loops only to a group this host has joined, so a stream nothing here
/// watches costs nothing extra.
pub const DEFAULT_MULTICAST_LOOP: bool = cfg!(target_os = "linux");

/// Most packets one burst will emit before returning to the pacer.
///
/// A bound, not a target: at 1080p60 a 1 ms burst is ~259 packets, so this
/// is roughly two frames' worth of backlog. It exists so that a caller that
/// dumps an enormous queue at once cannot keep the thread inside one burst
/// past its next shutdown check — and so a burst that hits this cap shows
/// up as a re-anchor rather than as a mystery.
const MAX_PACKETS_PER_BURST: usize = 8192;

/// Fraction of the burst period the TX thread declares as its computation
/// budget, on top of the spin margin, when the caller does not size the
/// reservation itself.
///
/// Measured, not guessed (M4-01). Emitting a 1080p60 burst — ~259 `send`
/// calls of 1220 bytes — cost **55.2% of a 1 ms period** over loopback on
/// an M2 Air, worst burst 796 µs. Half the period plus the spin margin is
/// therefore 550 µs of declared budget against ~600 µs of measured
/// cost, which is the right side of honest for two reasons:
///
/// - Loopback is the *expensive* case. Every `send` there runs the
///   receiver's whole input path inline on this thread; a real NIC hands
///   the frame to a driver queue and returns. The default is sized for the
///   measurement we have, and [`TxConfig::with_computation_ns`] exists for
///   the one you make on your own hardware.
/// - ADR 0009 clause 2 measured what the scheduler actually punishes, and
///   it is not overrun (1.5× measured clean) — it is a thread that never
///   blocks within a period. This one blocks for the ~350 µs it is not
///   emitting, every period, and [`TxPacerSnapshot::missed_boundaries`] is the
///   alarm for the day it stops.
const EMIT_BUDGET_NUMERATOR: u64 = 1;
const EMIT_BUDGET_DENOMINATOR: u64 = 2;

/// Nanoseconds in a second, for the once-a-second cadence the TX thread
/// re-reads its scheduling policy on.
const NS_PER_SEC: u64 = 1_000_000_000;

/// The kernel's admission bounds on `computation` (research/02): outside
/// them the reservation is simply refused, so a derived budget is clamped
/// into range rather than silently costing the thread its elevation.
const MIN_COMPUTATION_NS: u64 = 50_000;
const MAX_COMPUTATION_NS: u64 = 50_000_000;

// =====================================================================
// Which syscall puts the bytes on the wire
// =====================================================================

/// The mechanism the TX thread is actually sending with.
///
/// A runtime answer, for the same reason [`crate::ReceivePath`] is one: a
/// throughput number whose syscall path was left to chance cannot be
/// compared with any other. Which one is in force is reported by
/// [`TxSender::send_path`], never assumed — the batched path stands down
/// permanently if the kernel turns out not to have the syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendPath {
    /// One `send(2)` per datagram on a connected socket.
    ///
    /// Connected, so the kernel resolves the route once at
    /// [`TxSocket::open`] rather than on every datagram, and the hot path
    /// hands over a pointer and a length and nothing else.
    SocketSend,
    /// One `sendmsg_x(2)` per batch of datagrams on a connected socket
    /// (Darwin), up to [`sys::SEND_BATCH`](crate::sys) per call.
    ///
    /// The transmit mirror of [`ReceivePath`](crate::ReceivePath)'s
    /// batched read. Batches never cross a burst boundary — ADR 0008
    /// clause 3 gives spacing *within* a burst to the NIC, so grouping
    /// packets that were already leaving back-to-back changes nothing
    /// about when a burst departs, while grouping across a boundary would
    /// change the pacing itself.
    SendmsgX,
    /// One `sendmmsg(2)` per batch of datagrams on a connected socket
    /// (Linux, LX-02), up to `sys::SEND_BATCH` per call.
    ///
    /// Linux's own analogue of [`SendPath::SendmsgX`], with the same
    /// never-across-a-boundary rule. A separate variant for the same
    /// reason [`ReceivePath::SocketRecvmmsg`](crate::ReceivePath) is one:
    /// these enums record which syscall ran, and a bench artifact that
    /// called `sendmmsg` "sendmsg_x" would be a fiction. Use
    /// [`SendPath::is_batched`] where the question is "many per syscall
    /// or one".
    Sendmmsg,
    /// [`SendPath::Sendmmsg`] with UDP segmentation offload (MV-22): each
    /// run of equal-sized datagrams in a batch is one message, cut back
    /// into its datagrams by the NIC or the kernel's GSO (`UDP_SEGMENT`).
    /// The same datagrams on the same boundaries; the stack's cost is paid
    /// once per run instead of once per datagram.
    SendmmsgSegmented,
}

impl SendPath {
    /// One sentence for a bench artifact or a `--version`-style banner.
    pub fn describe(self) -> &'static str {
        match self {
            SendPath::SocketSend => {
                "one send(2) per datagram on a connected UDP socket \
                 (the portable path, and Darwin's fallback if sendmsg_x \
                 is ever withdrawn)"
            }
            SendPath::SendmsgX => {
                "one sendmsg_x(2) per batch of up to 64 datagrams on a \
                 connected UDP socket, never spanning a burst boundary \
                 (P-01: ~290k syscalls/s at 1080p60 was 98% of the TX \
                 thread)"
            }
            SendPath::Sendmmsg => {
                "one sendmmsg(2) per batch of up to 64 datagrams on a \
                 connected UDP socket, never spanning a burst boundary \
                 (Linux's own analogue of sendmsg_x, and a documented \
                 syscall rather than a semi-private one)"
            }
            SendPath::SendmmsgSegmented => {
                "one sendmmsg(2) per batch of up to 64 datagrams on a \
                 connected UDP socket, each run of equal-sized datagrams \
                 one segmented message (UDP_SEGMENT), never spanning a burst \
                 boundary (MV-22: the stack's per-datagram cost was the \
                 raw wall's pacer on Linux)"
            }
        }
    }

    /// Whether this path hands the kernel many datagrams per syscall, or
    /// one.
    ///
    /// The question [`TxPacerSnapshot::datagrams_per_syscall`] has to be
    /// read against — see the "What one syscall means" note at the top of this crate's `sys` module.
    pub fn is_batched(self) -> bool {
        matches!(
            self,
            SendPath::SendmsgX | SendPath::Sendmmsg | SendPath::SendmmsgSegmented
        )
    }
}

impl fmt::Display for SendPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendPath::SocketSend => f.write_str("socket-send"),
            SendPath::SendmsgX => f.write_str("sendmsg-x"),
            SendPath::Sendmmsg => f.write_str("sendmmsg"),
            SendPath::SendmmsgSegmented => f.write_str("sendmmsg-segmented"),
        }
    }
}

// =====================================================================
// Sockets
// =====================================================================

/// How to open one send socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxSocketConfig {
    /// Where the datagrams go: a multicast group and port, or a unicast
    /// address and port. The socket is *connected* to it, so one socket
    /// serves one destination and [`FlowId`](crate::FlowId) picks between them.
    pub destination: SocketAddrV4,
    /// Which interface to send from. [`InterfaceSelector::Default`] lets
    /// the kernel's routing table choose, which on a multi-homed host —
    /// the normal shape of a 2110 machine — is rarely what you meant.
    pub interface: InterfaceSelector,
    /// IP TTL. For multicast this is `IP_MULTICAST_TTL`, whose default
    /// this crate overrides — see [`DEFAULT_MULTICAST_TTL`].
    pub ttl: u32,
    /// Whether the IP stack delivers a copy of each multicast datagram
    /// back to sockets on this host (`IP_MULTICAST_LOOP`).
    ///
    /// [`DEFAULT_MULTICAST_LOOP`] unless set: on for Linux, where it is the
    /// only way a wall hears this host's own pattern (LX-13), and off
    /// elsewhere, where a stream this host originated is not a stream this
    /// host received and a receiver that quietly picked up its own
    /// sender's packets was the source of more than one confusing
    /// measurement. It has no effect on a BPF tap; see the module docs.
    pub multicast_loop: bool,
    /// `SO_SNDBUF` to request. Halved until the kernel accepts it; the
    /// accepted size is reported by [`TxSocket::send_buffer_bytes`].
    pub send_buffer_bytes: usize,
    /// The source port to send from, or zero for whichever the kernel
    /// gives (OBS-22). A restarted sender asks for the port it had, so a
    /// receiver filtering on its source sees the same flow. **Asked for,
    /// not insisted on**: a port another socket has taken since is no
    /// reason to refuse a stream, so the socket then takes any port and
    /// [`TxSocket::local_addr`] says which.
    pub source_port: u16,
}

impl TxSocketConfig {
    /// Send to an IPv4 multicast group.
    pub fn multicast(group: Ipv4Addr, port: u16) -> Self {
        Self {
            destination: SocketAddrV4::new(group, port),
            interface: InterfaceSelector::Default,
            ttl: DEFAULT_MULTICAST_TTL,
            multicast_loop: DEFAULT_MULTICAST_LOOP,
            send_buffer_bytes: DEFAULT_SEND_BUFFER_BYTES,
            source_port: 0,
        }
    }

    /// Send to a unicast address — the occasional point-to-point 2110
    /// link, and what the loopback tests use when they are not exercising
    /// a join.
    pub fn unicast(destination: SocketAddrV4) -> Self {
        Self {
            destination,
            interface: InterfaceSelector::Default,
            ttl: DEFAULT_MULTICAST_TTL,
            multicast_loop: DEFAULT_MULTICAST_LOOP,
            send_buffer_bytes: DEFAULT_SEND_BUFFER_BYTES,
            source_port: 0,
        }
    }

    /// Send from a specific interface.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Override the TTL.
    pub fn with_ttl(mut self, ttl: u32) -> Self {
        self.ttl = ttl;
        self
    }

    /// Turn `IP_MULTICAST_LOOP` on (or off again).
    pub fn with_multicast_loop(mut self, multicast_loop: bool) -> Self {
        self.multicast_loop = multicast_loop;
        self
    }

    /// Request a different `SO_SNDBUF`.
    pub fn with_send_buffer_bytes(mut self, bytes: usize) -> Self {
        self.send_buffer_bytes = bytes;
        self
    }

    /// Ask for a source port (zero: any). See [`Self::source_port`].
    pub fn with_source_port(mut self, port: u16) -> Self {
        self.source_port = port;
        self
    }
}

/// An open, configured, connected send socket.
///
/// Created before the TX thread starts, so every failure a human can fix
/// (no such interface, permission denied, unroutable destination) is
/// reported synchronously with the syscall that failed — the same contract
/// [`crate::RxSocket::bind`] keeps.
#[derive(Debug)]
pub struct TxSocket {
    socket: UdpSocket,
    destination: SocketAddrV4,
    local_addr: SocketAddrV4,
    send_buffer_bytes: usize,
    interface: ResolvedInterface,
    ttl: u32,
}

impl TxSocket {
    /// Open and configure per `config`, then connect to the destination.
    pub fn open(config: &TxSocketConfig) -> Result<Self, NetError> {
        let interface = config.interface.resolve()?;
        let destination = config.destination;
        let is_multicast = destination.ip().is_multicast();

        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .map_err(NetError::socket("socket(AF_INET, SOCK_DGRAM)"))?;

        let send_buffer_bytes = set_send_buffer_best_effort(&socket, config.send_buffer_bytes)
            .map_err(NetError::socket("SO_SNDBUF"))?;

        if is_multicast {
            // Which interface the group leaves by. Without this the kernel
            // picks from the routing table, which on a machine with a
            // management port and a media port is a coin toss.
            if !interface.name.is_empty() {
                socket
                    .set_multicast_if_v4(&interface.addr)
                    .map_err(NetError::socket("IP_MULTICAST_IF"))?;
            }
            socket
                .set_multicast_ttl_v4(config.ttl)
                .map_err(NetError::socket("IP_MULTICAST_TTL"))?;
            socket
                .set_multicast_loop_v4(config.multicast_loop)
                .map_err(NetError::socket("IP_MULTICAST_LOOP"))?;
        } else {
            socket
                .set_ttl_v4(config.ttl)
                .map_err(NetError::socket("IP_TTL"))?;
        }
        // A unicast socket has no `IP_MULTICAST_IF` to steer it, so naming
        // an interface means binding its address as the source; a
        // multicast one takes its source address from `IP_MULTICAST_IF` at
        // `connect`, bound or not.
        let source = if !is_multicast && !interface.name.is_empty() {
            interface.addr
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        // OBS-22: the port asked for, if it is free. Bound before `connect`,
        // which would otherwise bind an ephemeral one itself.
        let kept = config.source_port != 0
            && socket
                .bind(&SocketAddr::V4(SocketAddrV4::new(source, config.source_port)).into())
                .is_ok();
        if !kept && !source.is_unspecified() {
            socket
                .bind(&SocketAddr::V4(SocketAddrV4::new(source, 0)).into())
                .map_err(NetError::socket("bind(interface address)"))?;
        }

        // Connect, so the hot path is `send` rather than `sendto`: the
        // route lookup and the destination copy happen once, here, instead
        // of 259,000 times a second.
        socket
            .connect(&SocketAddr::V4(destination).into())
            .map_err(NetError::socket("connect"))?;

        // Non-blocking, because the TX thread must never wait on the
        // kernel: a blocking `send` inside a burst would eat the pacing
        // budget and, if it lasted a whole period, trip ADR 0009's
        // never-blocked demotion. A refused datagram is a counted drop —
        // see [`TxStatsSnapshot::drops_send_blocked`].
        socket
            .set_nonblocking(true)
            .map_err(NetError::socket("O_NONBLOCK"))?;

        let socket = UdpSocket::from(socket);
        let local_addr = match socket.local_addr() {
            Ok(SocketAddr::V4(v4)) => v4,
            Ok(_) => SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
            Err(e) => return Err(NetError::socket("getsockname")(e)),
        };

        Ok(Self {
            socket,
            destination,
            local_addr,
            send_buffer_bytes,
            interface,
            ttl: config.ttl,
        })
    }

    /// Where this socket sends.
    pub fn destination(&self) -> SocketAddrV4 {
        self.destination
    }

    /// The source address the kernel chose (or that was bound), resolved
    /// by `connect`. This is the address a receiver's SSM filter must
    /// name, so it is worth printing rather than guessing.
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// The send buffer the kernel actually gave us, from `getsockopt`.
    /// Read this, do not assume the request was honoured — the same
    /// platform caveats as [`crate::RxSocket::recv_buffer_bytes`] apply.
    pub fn send_buffer_bytes(&self) -> usize {
        self.send_buffer_bytes
    }

    /// The interface sends leave by (empty for
    /// [`InterfaceSelector::Default`]).
    pub fn interface_name(&self) -> &str {
        &self.interface.name
    }

    /// The TTL in force.
    pub fn ttl(&self) -> u32 {
        self.ttl
    }

    /// The descriptor the TX thread sends on. Crate-private: a raw fd
    /// handed out publicly is a lifetime this type cannot enforce.
    fn fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

/// Ask for `requested` bytes of send buffer; halve until the kernel stops
/// refusing. Returns the size `getsockopt` reports afterwards.
fn set_send_buffer_best_effort(socket: &Socket, requested: usize) -> io::Result<usize> {
    let mut want = requested;
    while want >= MIN_SEND_BUFFER_BYTES {
        if socket.set_send_buffer_size(want).is_ok() {
            break;
        }
        want /= 2;
    }
    socket.send_buffer_size()
}

// =====================================================================
// Configuration
// =====================================================================

/// How the TX thread paces, queues and declares itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxConfig {
    /// Packets the caller can have queued ahead of the TX thread, rounded
    /// up to a power of two. This is the sender's lookahead: at 1080p60
    /// rate, 8192 slots is ~32 ms of packets waiting to depart.
    pub queue_capacity: usize,
    /// Burst boundary spacing. See [`DEFAULT_BURST_PERIOD_NS`] for the
    /// CPU-versus-smoothness trade this knob controls.
    pub burst_period_ns: u64,
    /// How much of each wait is spun rather than slept
    /// ([`DEFAULT_SPIN_MARGIN_NS`]).
    pub spin_margin_ns: u64,
    /// How late a packet may leave before it is counted late. `None`
    /// means one burst period, which is the smallest threshold this
    /// sender can honestly hold: a target falling between two boundaries
    /// is served by the boundary at or before it, so sub-burst precision
    /// is not something a burst pacer has to sell.
    pub late_threshold_ns: Option<u64>,
    /// The `computation` to declare to the scheduler, in nanoseconds per
    /// burst period. `None` derives it from the burst period and spin
    /// margin — see [`TxConfig::computation_ns`].
    ///
    /// Whatever is asked for, what is *in force* is read back and reported
    /// by [`TxSender::thread_reservation`] (ADR 0009: `KERN_SUCCESS` does
    /// not mean "what you asked for").
    pub computation_ns: Option<u64>,
    /// Ask for no real-time reservation at all.
    ///
    /// For tests and for a caller that would rather be a good citizen than
    /// a punctual one. The thread still paces; it is just easier for a busy
    /// machine to knock off its boundaries.
    pub elevate_thread: bool,
    /// Slots in a second queue for packets built just before they leave,
    /// or zero for none (LAT-03). See [`TxSender::try_send_jit`].
    pub jit_lane_capacity: usize,
}

impl TxConfig {
    /// Defaults: ADR 0008's ~1 ms burst, a 50 µs spin margin, a derived
    /// reservation.
    pub fn new(queue_capacity: usize) -> Self {
        Self {
            queue_capacity,
            burst_period_ns: DEFAULT_BURST_PERIOD_NS,
            spin_margin_ns: DEFAULT_SPIN_MARGIN_NS,
            late_threshold_ns: None,
            computation_ns: None,
            elevate_thread: true,
            jit_lane_capacity: 0,
        }
    }

    /// Give the TX thread a second queue, `capacity` slots deep, for
    /// packets built just before they leave (LAT-03).
    ///
    /// The main queue's contract is non-decreasing departures, so a packet
    /// built a millisecond before it leaves cannot go behind a frame queued
    /// a frame period ahead: it would wait for the frame. The lane is a
    /// second ring the TX thread merges with the first by departure, each
    /// burst. A sender's sound is the case it exists for: taken out of a
    /// host's ring per packet, as late as it can still leave on time.
    pub fn with_jit_lane(mut self, capacity: usize) -> Self {
        self.jit_lane_capacity = capacity;
        self
    }

    /// Set the burst period.
    ///
    /// There is no scheduler floor here (research/02 overturned the belief
    /// that there was): the kernel validates the *computation* budget,
    /// never the period. What a shorter period costs is CPU — ~5% of a
    /// core at 500 µs–1 ms, ~23% at 100 µs, ~49% at 50 µs, per stream.
    pub fn with_burst_period_ns(mut self, ns: u64) -> Self {
        self.burst_period_ns = ns;
        self
    }

    /// Set the spin margin. Must cover the sleep's own overshoot to buy
    /// anything; at or above the burst period it becomes a pure spin,
    /// which is a whole core per stream.
    pub fn with_spin_margin_ns(mut self, ns: u64) -> Self {
        self.spin_margin_ns = ns;
        self
    }

    /// Count a packet late only when it leaves more than this long after
    /// its target.
    pub fn with_late_threshold_ns(mut self, ns: u64) -> Self {
        self.late_threshold_ns = Some(ns);
        self
    }

    /// Declare a specific computation budget instead of the derived one.
    pub fn with_computation_ns(mut self, ns: u64) -> Self {
        self.computation_ns = Some(ns);
        self
    }

    /// Run the TX thread at ordinary priority.
    pub fn without_elevation(mut self) -> Self {
        self.elevate_thread = false;
        self
    }

    /// The lateness threshold in force.
    pub fn late_threshold(&self) -> u64 {
        self.late_threshold_ns.unwrap_or(self.burst_period_ns)
    }

    /// The computation budget this configuration will declare.
    ///
    /// The derivation, when the caller does not supply one: the spin
    /// margin (spent every period, by construction) plus half the period
    /// for emitting the burst (measured at 1080p60 — see
    /// `EMIT_BUDGET_NUMERATOR`), clamped into the kernel's admission
    /// window of 50 µs to 50 ms and never allowed to exceed the period
    /// itself, because declaring more CPU than a period contains is not a
    /// budget, it is a wish.
    pub fn computation_ns(&self) -> u64 {
        if let Some(ns) = self.computation_ns {
            return ns;
        }
        let emit =
            self.burst_period_ns.saturating_mul(EMIT_BUDGET_NUMERATOR) / EMIT_BUDGET_DENOMINATOR;
        emit.saturating_add(self.spin_margin_ns)
            .min(self.burst_period_ns.max(MIN_COMPUTATION_NS))
            .clamp(MIN_COMPUTATION_NS, MAX_COMPUTATION_NS)
    }
}

// =====================================================================
// Counters
// =====================================================================

/// Counters for everything the TX thread does with a packet.
///
/// packet-model.md rule 3, on the sending side: every packet that does not
/// reach the wire increments a named counter. Relaxed atomics, read by
/// whoever is monitoring via [`TxStats::snapshot`].
#[derive(Debug, Default)]
pub struct TxStats {
    packets: AtomicU64,
    bytes: AtomicU64,
    packets_late: AtomicU64,
    late_ns_total: AtomicU64,
    late_ns_max: AtomicU64,
    drops_send_blocked: AtomicU64,
    drops_send_error: AtomicU64,
    last_send_errno: AtomicI32,
    drops_unknown_flow: AtomicU64,
    drops_shutdown: AtomicU64,
    queue_full: AtomicU64,
    pool_exhausted: AtomicU64,
}

impl TxStats {
    /// A consistent-enough view for reporting, with the same caveat as
    /// [`crate::RxStats::snapshot`]: counters are read one at a time, so a
    /// snapshot taken mid-burst can show a packet counted in one field and
    /// not yet in another. No count is ever lost.
    pub fn snapshot(&self) -> TxStatsSnapshot {
        TxStatsSnapshot {
            packets: self.packets.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            packets_late: self.packets_late.load(Ordering::Relaxed),
            late_ns_total: self.late_ns_total.load(Ordering::Relaxed),
            late_ns_max: self.late_ns_max.load(Ordering::Relaxed),
            drops_send_blocked: self.drops_send_blocked.load(Ordering::Relaxed),
            drops_send_error: self.drops_send_error.load(Ordering::Relaxed),
            last_send_errno: self.last_send_errno.load(Ordering::Relaxed),
            drops_unknown_flow: self.drops_unknown_flow.load(Ordering::Relaxed),
            drops_shutdown: self.drops_shutdown.load(Ordering::Relaxed),
            queue_full: self.queue_full.load(Ordering::Relaxed),
            pool_exhausted: self.pool_exhausted.load(Ordering::Relaxed),
        }
    }
}

/// A read of [`TxStats`] at one moment.
///
/// The counter-placement rule ratified in M2-09 decides what belongs in
/// [`TxStatsSnapshot::drops`]: a packet counts as a drop when **this
/// sender held it and it never reached the wire**. `queue_full` and
/// `pool_exhausted` are therefore outside it — nothing was destroyed,
/// the caller was told no and still holds what it offered — while
/// `drops_send_blocked`, `drops_send_error`, `drops_unknown_flow` and
/// `drops_shutdown` are inside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxStatsSnapshot {
    /// Datagrams handed to the kernel.
    pub packets: u64,
    /// Payload bytes in those datagrams (UDP payload only, so this
    /// undercounts wire bytes by 28 per packet, exactly as
    /// [`crate::RxStatsSnapshot::bytes`] does).
    pub bytes: u64,
    /// Packets whose burst departed more than the configured threshold
    /// after their target [`TxPacket::depart`].
    ///
    /// The sender-side honesty counter. A packet is timed from the
    /// **boundary its burst left on**, not from the moment its own `send`
    /// returned: ADR 0008 clause 3 gives intra-burst spacing to the NIC,
    /// so claiming per-packet departure precision would be claiming
    /// something this design deliberately does not have. Non-zero here
    /// means either the caller queued packets after their time had passed,
    /// or the thread could not hold its cadence — [`TxPacerSnapshot`]
    /// distinguishes the two.
    pub packets_late: u64,
    /// Summed lateness of those packets, nanoseconds. With
    /// `packets_late` this gives a mean without needing a histogram on the
    /// hot path.
    pub late_ns_total: u64,
    /// The worst single lateness seen, nanoseconds.
    pub late_ns_max: u64,
    /// Packets the kernel had no room for (`EWOULDBLOCK`, `ENOBUFS`): the
    /// send buffer or the interface queue was full.
    ///
    /// A drop, and the sender-side twin of
    /// [`crate::RxStatsSnapshot::drops_queue_full`]. The packet is
    /// discarded rather than retried on the next boundary, deliberately: a
    /// retry would hold the queue behind a socket that may never drain,
    /// turning counted loss into an invisible stall.
    pub drops_send_blocked: u64,
    /// Packets a `send` refused for any other reason — unusual, and worth
    /// showing to a human.
    pub drops_send_error: u64,
    /// The errno of the **most recent** such refusal, or 0 if there has
    /// not been one.
    ///
    /// # Why this field exists, and why it is the last one rather than a
    /// histogram
    ///
    /// The 2026-09-16 bench day spent an evening establishing that
    /// lab-brat's apparent "`en0` fault" — senders dying at almost
    /// exactly one second with millions of `drops_send_error` — was
    /// macOS **Local Network privacy** (TCC) denying a detached process
    /// its LAN traffic. The kernel says so precisely, in the errno:
    /// `EPERM` there, against the `ENOBUFS` a genuine queue overflow
    /// gives, which is already counted separately as
    /// `drops_send_blocked`. The count alone could not tell those apart
    /// and an evening went into proving by other means what one number
    /// would have said.
    ///
    /// **The last, not every one.** A burst of send errors is one cause —
    /// a permission denied, a route gone, an interface down — and the
    /// most recent is the live one. Per-errno counters would cost a
    /// growing table on a hot path to describe a situation that has never
    /// had two causes at once.
    ///
    /// `i32` and 0-for-none rather than `Option<i32>`: this is read off
    /// an atomic on the TX thread's own counters, and 0 is not a valid
    /// errno.
    pub last_send_errno: i32,
    /// Packets naming a [`FlowId`](crate::FlowId) with no socket behind it.
    ///
    /// A caller bug, counted rather than panicked (conventions.md:
    /// library crates never panic on bad input) and rather than silently
    /// dropped (packet-model.md rule 3).
    pub drops_unknown_flow: u64,
    /// Packets still queued when the sender was shut down.
    ///
    /// Not an error — a caller that wants everything sent waits for the
    /// counters to balance before dropping the sender — but never silent:
    /// these packets were accepted and never transmitted.
    pub drops_shutdown: u64,
    /// Offers [`TxSender::try_send`] refused because the queue was full.
    ///
    /// **Not** a drop: the packet was handed straight back to the caller,
    /// still intact, to retry or abandon as it sees fit. Counted anyway,
    /// because a rising number here is the sender telling the caller it is
    /// producing faster than the pacer will emit.
    pub queue_full: u64,
    /// Times [`TxSender::acquire`] found no free buffer.
    ///
    /// **Not** a drop either — no packet existed yet — but the other half
    /// of the backpressure story: every buffer is in flight or in the
    /// queue, and the pool is too small for the lookahead the caller
    /// wants.
    pub pool_exhausted: u64,
}

impl TxStatsSnapshot {
    /// What the most recent send error was, as a sentence an operator can
    /// act on — or `None` when there has not been one.
    ///
    /// The same shape as [`crate::RxLinkSnapshot::note`] on the receive
    /// side: a snapshot answers with a line to print, not a code to look
    /// up, because the reader of a bench artifact is not holding
    /// `errno.h`.
    ///
    /// **Only the errnos a LAN send actually returns** are spelled out.
    /// Enumerating `errno.h` would be a table nobody maintains and most
    /// of whose rows a `sendmsg` to a multicast group cannot produce;
    /// anything unlisted comes back as its number, which is still
    /// strictly more than the count alone said. `ENOBUFS` is deliberately
    /// absent — a full queue is `drops_send_blocked`, never a send error,
    /// and it never reaches this field.
    pub fn send_error_note(&self) -> Option<String> {
        if self.last_send_errno == 0 {
            return None;
        }
        Some(match self.last_send_errno {
            // The 2026-09-16 bench day's finding, in the one sentence
            // that would have saved it: a detached process on macOS is
            // denied LAN traffic until Local Network is granted, and the
            // send starts failing about a second in.
            libc::EPERM => "Operation not permitted — check Local Network privacy".to_string(),
            libc::EHOSTUNREACH => {
                "No route to host — check the interface and its subnet".to_string()
            }
            libc::EHOSTDOWN => "Host is down".to_string(),
            libc::ENETDOWN => "Network is down — the interface lost its link".to_string(),
            libc::EADDRNOTAVAIL => {
                "Cannot assign requested address — the interface may have changed address"
                    .to_string()
            }
            other => format!("errno {other}"),
        })
    }

    /// Packets this sender accepted responsibility for: sent, plus every
    /// one it held and did not send.
    pub fn accepted(&self) -> u64 {
        self.packets + self.drops()
    }

    /// Packets accepted and never transmitted. The number that matters.
    pub fn drops(&self) -> u64 {
        self.drops_send_blocked
            + self.drops_send_error
            + self.drops_unknown_flow
            + self.drops_shutdown
    }

    /// Mean lateness of the late packets, nanoseconds; `None` when none
    /// were late.
    pub fn mean_late_ns(&self) -> Option<f64> {
        (self.packets_late > 0).then(|| self.late_ns_total as f64 / self.packets_late as f64)
    }
}

/// How well the TX thread held its burst boundaries, and what that cost.
///
/// Separate from [`TxStatsSnapshot`] on purpose: packet-model.md's ratified
/// machine/stream split says a snapshot that is a pure function of the
/// *stream* stays golden-testable, and anything that is a function of the
/// *machine* — [`ThreadReservation`], [`crate::ReceivePath`], this — lives
/// beside it, never inside it. Two runs of the same stream on two machines
/// must produce identical `TxStatsSnapshot`s and different
/// `TxPacerSnapshot`s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxPacerSnapshot {
    /// The burst period in force, nanoseconds — measured through the
    /// counter's own units, not echoed back from the request.
    pub burst_period_ns: u64,
    /// The spin margin in force, nanoseconds.
    pub spin_margin_ns: u64,
    /// Burst boundaries the thread woke on.
    pub bursts: u64,
    /// Boundaries at which at least one packet was due. The difference
    /// from `bursts` is idle pacing — the thread holding its cadence with
    /// nothing to send.
    pub bursts_with_packets: u64,
    /// Most packets emitted in one burst.
    pub burst_packets_max: u64,
    /// Burst boundaries that went by while a previous burst was still
    /// being emitted, and were therefore never woken for.
    ///
    /// **The number to look at first.** Zero means the cadence held. Any
    /// other number means the thread is at or past its capacity — and,
    /// because a burst that fills its period is a burst that never
    /// blocked, that it is approaching the demotion ADR 0009 measured the
    /// scheduler handing to threads which never yield. The fix is a longer
    /// burst period (more packets per wakeup, fewer wakeups) or less work
    /// per packet, not a smaller one.
    ///
    /// The schedule itself survives: a missed boundary is skipped on the
    /// original grid rather than re-anchored to the present, so the sender
    /// catches up instead of keeping the delay forever. M4-01 measured
    /// both behaviours; `crate::pacer` records why this one won.
    pub missed_boundaries: u64,
    /// Summed absolute boundary error, nanoseconds: how far each wakeup
    /// landed from the boundary it aimed at.
    pub boundary_error_ns_total: u64,
    /// The worst single boundary error, nanoseconds. On an idle machine
    /// this is a preemption, not a pacing failure — research/02 measured
    /// p99 ≈ 166 ns at this configuration with maxima far above it.
    pub boundary_error_ns_max: u64,
    /// Send syscalls the TX thread issued.
    ///
    /// The transmit mirror of
    /// [`RxLoopSnapshot::reads`](crate::RxLoopSnapshot::reads), and the
    /// number that says whether batching is doing anything: divide
    /// [`TxStatsSnapshot::packets`] by this for datagrams per syscall.
    /// One means the sender is making a syscall per packet — ~290k a
    /// second at 1080p60, which P-01 measured as 98% of the TX thread on
    /// a real NIC. A batched sender under load reports tens.
    ///
    /// A machine fact, not a stream fact, which is why it lives here: the
    /// same flow reports a different number on a platform without
    /// `sendmsg_x`.
    pub send_calls: u64,
    /// Summed time spent emitting bursts, nanoseconds.
    pub emit_ns_total: u64,
    /// The longest single burst emission, nanoseconds. Compare with
    /// `burst_period_ns`: a burst approaching its period is the same
    /// warning `missed_boundaries` gives, one step earlier.
    pub emit_ns_max: u64,
    /// Waits that could not block, because the boundary was already
    /// inside the spin margin when the wait began.
    ///
    /// ADR 0009 clause 2's demotion trigger, counted. `missed_boundaries`
    /// only fires once a burst has overrun a *whole* period; this fires as
    /// soon as one has eaten everything but the margin, which is already
    /// the state the scheduler punishes. A sender with this climbing and
    /// `missed_boundaries` still at zero is a sender whose next
    /// disturbance is the one that shows.
    pub sleeps_skipped: u64,
    /// Times the TX thread re-read its own scheduling policy.
    ///
    /// About once a second, never per burst — one Mach RPC.
    pub reservation_checks: u64,
    /// How many of those checks found the real-time reservation gone.
    ///
    /// A reservation is granted once, at thread start, and ADR 0009
    /// records that the kernel takes it away again from a thread that
    /// stops yielding. Nothing read it back after startup before P-06,
    /// which is why "is the reservation still being granted under load?"
    /// had no answer. Non-zero here means the pacer spent that part of the
    /// run as an ordinary timeshare thread, and every lateness figure
    /// beside it should be read in that light.
    pub reservation_lost: u64,
    /// Turns the spin loop made, summed over the run.
    pub spin_iterations: u64,
    /// Nanoseconds spent spinning, summed over the run.
    ///
    /// With [`spin_iterations`](Self::spin_iterations) this is a clock-rate
    /// probe the pacer gets for free — see
    /// [`TxPacerSnapshot::spin_turns_per_us`]. It is *not* a cost figure:
    /// the spin is bought deliberately, and research/02 priced it.
    pub spin_ns: u64,
}

impl TxPacerSnapshot {
    /// Turns of the pacer's spin loop per microsecond of spinning, or
    /// `None` before it has spun.
    ///
    /// The spin loop body is fixed work — one counter read, one compare,
    /// one `YIELD` — so how many turns fit in a microsecond falls when the
    /// core running them slows down, and is untouched by how busy the rest
    /// of the machine is. That makes it the unprivileged answer to a
    /// question `powermetrics` would otherwise own: on a fanless machine,
    /// did the core get *slower* (thermal), or did the thread stop being
    /// *run* (scheduling)? The two look identical in every lateness
    /// counter and opposite in this one.
    ///
    /// Compare a window against the same machine's own idle figure, never
    /// against another machine's: it is a relative probe, and its absolute
    /// value means nothing across chips.
    pub fn spin_turns_per_us(&self) -> Option<f64> {
        (self.spin_ns > 0).then(|| self.spin_iterations as f64 * 1_000.0 / self.spin_ns as f64)
    }

    /// Mean absolute boundary error, nanoseconds; `None` before the first
    /// boundary.
    pub fn mean_boundary_error_ns(&self) -> Option<f64> {
        (self.bursts > 0).then(|| self.boundary_error_ns_total as f64 / self.bursts as f64)
    }

    /// Fraction of elapsed time spent emitting.
    ///
    /// The duty cycle a reservation's `computation` field is a promise
    /// about — measure with this, then declare it via
    /// [`TxConfig::with_computation_ns`]. It excludes the spin margin,
    /// which is spent in every period by construction.
    ///
    /// The denominator counts the boundaries that went by *unwoken* as
    /// well as the ones the thread woke for. Dividing by `bursts` alone
    /// would be dividing elapsed emit time by less than the elapsed time,
    /// which reports duty cycles above 100% for a sender that is merely
    /// behind — a number that reads like an impossibility and is only a
    /// mis-normalisation.
    /// Datagrams the kernel took per send syscall, given the stream
    /// counters that go with this pacer reading.
    ///
    /// `None` before the first syscall. One means no batching is
    /// happening; at 1080p60 with a 1 ms burst the ceiling is the batch
    /// size, and what the bench actually sees is the mean burst divided
    /// across it.
    ///
    /// # What the denominator counts, and how to compare two machines
    ///
    /// [`TxPacerSnapshot::send_calls`] is incremented **once per
    /// `sys::SendBatch::send`**, so this figure is honest
    /// exactly to the extent that one of those is one trip into the
    /// kernel. It is, on every platform this crate targets — `sendmsg_x`
    /// on Darwin, `sendmmsg` on Linux — and it is not on a platform with
    /// neither, where a batch is a loop of `send` and this figure is
    /// therefore 1 by construction. Which case a given run was in is
    /// [`TxSender::send_path`], recorded beside every bench artifact for
    /// exactly this reason. See the "What one syscall means" note at the top of this crate's `sys` module for
    /// the full statement, and LX-02's SESSION-NOTES for the bug that made it
    /// necessary: before that fix the Linux arm looped `count` real
    /// syscalls and counted one, reporting up to 64 where the truth was 1.
    pub fn datagrams_per_syscall(&self, stats: &TxStatsSnapshot) -> Option<f64> {
        (self.send_calls > 0).then(|| stats.packets as f64 / self.send_calls as f64)
    }

    pub fn emit_duty_cycle(&self) -> Option<f64> {
        let boundaries = self.bursts + self.missed_boundaries;
        (boundaries > 0 && self.burst_period_ns > 0)
            .then(|| self.emit_ns_total as f64 / (boundaries * self.burst_period_ns) as f64)
    }
}

/// The live half of [`TxPacerSnapshot`], written only by the TX thread.
#[derive(Debug, Default)]
struct PacerCounters {
    bursts: AtomicU64,
    bursts_with_packets: AtomicU64,
    burst_packets_max: AtomicU64,
    missed_boundaries: AtomicU64,
    boundary_error_ns_total: AtomicU64,
    boundary_error_ns_max: AtomicU64,
    emit_ns_total: AtomicU64,
    emit_ns_max: AtomicU64,
    send_calls: AtomicU64,
    sleeps_skipped: AtomicU64,
    reservation_checks: AtomicU64,
    reservation_lost: AtomicU64,
    spin_iterations: AtomicU64,
    spin_ns: AtomicU64,
    /// Published once, by the TX thread, from the pacer it built.
    burst_period_ns: AtomicU64,
    spin_margin_ns: AtomicU64,
}

impl PacerCounters {
    fn snapshot(&self) -> TxPacerSnapshot {
        TxPacerSnapshot {
            burst_period_ns: self.burst_period_ns.load(Ordering::Relaxed),
            spin_margin_ns: self.spin_margin_ns.load(Ordering::Relaxed),
            bursts: self.bursts.load(Ordering::Relaxed),
            bursts_with_packets: self.bursts_with_packets.load(Ordering::Relaxed),
            burst_packets_max: self.burst_packets_max.load(Ordering::Relaxed),
            missed_boundaries: self.missed_boundaries.load(Ordering::Relaxed),
            boundary_error_ns_total: self.boundary_error_ns_total.load(Ordering::Relaxed),
            boundary_error_ns_max: self.boundary_error_ns_max.load(Ordering::Relaxed),
            emit_ns_total: self.emit_ns_total.load(Ordering::Relaxed),
            emit_ns_max: self.emit_ns_max.load(Ordering::Relaxed),
            send_calls: self.send_calls.load(Ordering::Relaxed),
            sleeps_skipped: self.sleeps_skipped.load(Ordering::Relaxed),
            reservation_checks: self.reservation_checks.load(Ordering::Relaxed),
            reservation_lost: self.reservation_lost.load(Ordering::Relaxed),
            spin_iterations: self.spin_iterations.load(Ordering::Relaxed),
            spin_ns: self.spin_ns.load(Ordering::Relaxed),
        }
    }
}

// =====================================================================
// The sender handle
// =====================================================================

/// The caller's handle on a running TX thread.
///
/// Single-producer by construction: [`TxSender::try_send`] takes `&mut
/// self`, because the queue behind it is the same lock-free SPSC ring the
/// receive path uses and a second producer would corrupt it. Send the
/// handle to whichever thread produces packets; do not share it.
///
/// Dropping it stops the thread, discarding anything still queued and
/// counting it in [`TxStatsSnapshot::drops_shutdown`].
#[derive(Debug)]
pub struct TxSender {
    queue: spsc::Producer<TxPacket>,
    /// The just-in-time lane, when [`TxConfig::with_jit_lane`] asked for one.
    jit: Option<spsc::Producer<TxPacket>>,
    pool: BufferPool,
    stats: Arc<TxStats>,
    pacer: Arc<PacerCounters>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    reservation: Option<ThreadReservation>,
    path: SendPath,
    late_threshold_ns: u64,
}

impl TxSender {
    /// Take a buffer to fill, or `None` if every one is in flight.
    ///
    /// The TX mirror of the receive path's pool discipline: the caller
    /// fills this, wraps it in a [`TxPacket`] and hands it over; the buffer
    /// returns to the pool when the TX thread has sent it. `None` is
    /// backpressure, not loss — nothing has been dropped, there is simply
    /// no free buffer yet — and it is counted in
    /// [`TxStatsSnapshot::pool_exhausted`] so the condition is visible
    /// rather than a mystery slowdown in the caller.
    pub fn acquire(&self) -> Option<PoolBuf> {
        match self.pool.acquire() {
            Some(buf) => Some(buf),
            None => {
                self.stats.pool_exhausted.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Queue a packet for departure, or hand it back if the queue is full.
    ///
    /// Never blocks and never allocates. `Err(packet)` means the caller is
    /// producing faster than the pacer emits: retry it, or drop it and
    /// decide for yourself what that means for your stream. The pool
    /// buffer travels with the packet either way, so an abandoned packet
    /// recycles its buffer when it falls out of scope.
    ///
    /// Queue packets in non-decreasing [`TxPacket::depart`] order — see
    /// that type's contract for why.
    pub fn try_send(&mut self, packet: TxPacket) -> Result<(), TxPacket> {
        match self.queue.try_push(packet) {
            Ok(()) => Ok(()),
            Err(packet) => {
                self.stats.queue_full.fetch_add(1, Ordering::Relaxed);
                Err(packet)
            }
        }
    }

    /// Queue a packet on the just-in-time lane (LAT-03), or hand it back if
    /// the lane is full.
    ///
    /// For a packet built moments before it leaves, beside a main queue
    /// that runs further ahead: the TX thread takes from whichever lane
    /// departs first, so this one does not wait behind packets queued
    /// earlier for later. The lane keeps the main queue's rules among its
    /// own packets (non-decreasing `depart`, never blocks, never
    /// allocates), and the same departure contract: a packet queued a
    /// burst period or more before its target leaves at the boundary at or
    /// before it. One handed over later leaves on the first boundary after
    /// it was queued, which can be after its target.
    ///
    /// Without a lane this is [`try_send`](Self::try_send): one queue, the
    /// caller keeps the order.
    pub fn try_send_jit(&mut self, packet: TxPacket) -> Result<(), TxPacket> {
        let Some(jit) = &self.jit else {
            return self.try_send(packet);
        };
        match jit.try_push(packet) {
            Ok(()) => Ok(()),
            Err(packet) => {
                self.stats.queue_full.fetch_add(1, Ordering::Relaxed);
                Err(packet)
            }
        }
    }

    /// Whether this sender has a just-in-time lane.
    pub fn has_jit_lane(&self) -> bool {
        self.jit.is_some()
    }

    /// Packets waiting to depart. A snapshot; the TX thread is draining it.
    ///
    /// Note this does not include the one packet the TX thread may be
    /// holding back because it is not due yet, so `queued() == 0` is not
    /// quite "everything has been sent". To wait for that, wait for the
    /// counters to balance: `stats_snapshot().accepted()` equal to what
    /// you offered.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Slots the queue holds — the requested capacity rounded up to a
    /// power of two.
    pub fn queue_capacity(&self) -> usize {
        self.queue.capacity()
    }

    /// The buffer pool this sender draws from, for a caller that wants to
    /// watch it or fill buffers on another thread.
    pub fn pool(&self) -> &BufferPool {
        &self.pool
    }

    /// Whether the TX thread is still running.
    pub fn is_running(&self) -> bool {
        !self.queue.is_disconnected()
    }

    /// The real-time reservation the TX thread is actually running under,
    /// or `None` at ordinary priority.
    ///
    /// Read this rather than assuming: elevation is best-effort, and per
    /// ADR 0009 a *granted* reservation is not necessarily the requested
    /// one — the kernel silently raises `computation` to `constraint / 2`.
    /// What comes back here is what `thread_policy_get` says is in force.
    pub fn thread_reservation(&self) -> Option<ThreadReservation> {
        self.reservation
    }

    /// Which syscall the TX thread is putting bytes on the wire with.
    pub fn send_path(&self) -> SendPath {
        self.path
    }

    /// The lateness threshold in force, nanoseconds.
    pub fn late_threshold_ns(&self) -> u64 {
        self.late_threshold_ns
    }

    /// The live counters, shareable with a monitoring thread.
    pub fn stats(&self) -> Arc<TxStats> {
        Arc::clone(&self.stats)
    }

    /// Stream counters as of now.
    pub fn stats_snapshot(&self) -> TxStatsSnapshot {
        self.stats.snapshot()
    }

    /// Pacing quality as of now.
    pub fn pacer_snapshot(&self) -> TxPacerSnapshot {
        self.pacer.snapshot()
    }

    /// Stop the TX thread and wait for it, returning the final counters.
    ///
    /// Anything still queued is discarded and counted in
    /// [`TxStatsSnapshot::drops_shutdown`]; wait for the counters to
    /// balance first if you meant to send it.
    pub fn shutdown(mut self) -> TxStatsSnapshot {
        self.stop();
        self.stats.snapshot()
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TxSender {
    fn drop(&mut self) {
        self.stop();
    }
}

// =====================================================================
// Starting the thread
// =====================================================================

/// Start the TX thread for `sockets`.
///
/// The thread owns the sockets for its lifetime, wakes on burst boundaries
/// per `config`, and emits every queued packet whose
/// [`TxPacket::depart`] falls before the next boundary. It never blocks on
/// the kernel and never allocates: a datagram the socket will not take is
/// dropped and counted, exactly as the receive path drops what it cannot
/// deliver.
///
/// `pool` is where [`TxSender::acquire`] draws buffers from. Size it from
/// the lookahead you want — a buffer is in the pool's hands from the moment
/// the caller fills it until the TX thread has sent it, so the pool must
/// cover the queue plus whatever the caller holds while building a frame.
///
/// `timebase` is the clock [`TxPacket::depart`] is expressed in. It is read
/// once per burst, not once per packet.
pub fn spawn_tx(
    sockets: Vec<TxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    config: &TxConfig,
) -> Result<TxSender, NetError> {
    if sockets.is_empty() {
        return Err(NetError::InvalidSocketSet {
            reason: "at least one socket is required",
        });
    }
    if sockets.len() > u16::MAX as usize {
        return Err(NetError::InvalidSocketSet {
            reason: "more sockets than FlowId can label",
        });
    }
    if config.queue_capacity == 0 {
        return Err(NetError::InvalidQueueCapacity);
    }
    if config.burst_period_ns == 0 {
        return Err(NetError::InvalidBurstPeriod);
    }

    // LX-16: a real-time pacer on a CPU doing the media NIC's receive
    // softirq starves it (the NIC then drops for want of descriptors), so
    // it keeps off them as the receive threads do.
    let placement =
        crate::cpus::placement_off_interrupts(sockets.iter().map(TxSocket::interface_name));

    let (producer, consumer) = spsc::channel::<TxPacket>(config.queue_capacity);
    let (jit_producer, jit_consumer) = match config.jit_lane_capacity {
        0 => (None, None),
        capacity => {
            let (producer, consumer) = spsc::channel::<TxPacket>(capacity);
            (Some(producer), Some(consumer))
        }
    };
    let stats = Arc::new(TxStats::default());
    let pacer_counters = Arc::new(PacerCounters::default());
    let stop = Arc::new(AtomicBool::new(false));

    let thread_stats = Arc::clone(&stats);
    let thread_pacer = Arc::clone(&pacer_counters);
    let thread_stop = Arc::clone(&stop);
    // The TX thread reports its own scheduling back before it sends
    // anything, so `TxSender::thread_reservation` is exact from the moment
    // `spawn_tx` returns rather than eventually-correct — M2-06's
    // rendezvous, reused. One handshake at startup, never touched again.
    let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);

    let burst_period_ns = config.burst_period_ns;
    let spin_margin_ns = config.spin_margin_ns;
    let late_threshold_ns = config.late_threshold();
    let computation_ns = config.computation_ns();
    let elevate = config.elevate_thread;

    let thread = thread::Builder::new()
        .name("lunalux-tx".to_string())
        .spawn(move || {
            // ADR 0009's reservation, asked for before the first boundary.
            // Best-effort: a refusal leaves the thread at default priority,
            // where it still paces — just less punctually. `period` is the
            // burst period because that is genuinely how often this thread
            // wants CPU, unlike the RX thread whose reservation is a floor
            // on CPU share rather than a wakeup timer.
            let reservation = if elevate {
                if let Some(cpus) = &placement {
                    crate::cpus::place_this_thread(cpus);
                }
                sys::elevate_pacer_thread(burst_period_ns, computation_ns)
            } else {
                None
            };
            let _ = policy_tx.send(reservation);

            tx_loop(
                sockets,
                timebase,
                Lanes {
                    main: consumer,
                    jit: jit_consumer,
                },
                thread_stats,
                thread_pacer,
                thread_stop,
                TxLoopConfig {
                    burst_period_ns,
                    spin_margin_ns,
                    late_threshold_ns,
                },
            );
        })
        .map_err(|source| NetError::SpawnTxThread { source })?;

    // A send error means the thread died before it could report; the
    // sender below will see the disconnected queue and say so.
    let reservation = policy_rx.recv().unwrap_or(None);

    Ok(TxSender {
        queue: producer,
        jit: jit_producer,
        pool,
        stats,
        pacer: pacer_counters,
        stop,
        thread: Some(thread),
        reservation,
        // *Whether* the batched send is in force is a runtime answer
        // (`sendmsg_x` can withdraw itself mid-process, and a refused
        // `sendmmsg` stands down the same way); *which* syscall it would
        // be is a build-time fact.
        path: if !sys::SendBatch::is_batched() {
            SendPath::SocketSend
        } else if cfg!(target_os = "linux") && sys::SendBatch::is_segmented() {
            SendPath::SendmmsgSegmented
        } else if cfg!(target_os = "linux") {
            SendPath::Sendmmsg
        } else {
            SendPath::SendmsgX
        },
        late_threshold_ns,
    })
}

/// What the TX thread needs from [`TxConfig`], flattened for the move into
/// the closure.
struct TxLoopConfig {
    burst_period_ns: u64,
    spin_margin_ns: u64,
    late_threshold_ns: u64,
}

/// The queues the TX thread drains: the main one, and the just-in-time
/// lane when there is one (LAT-03).
struct Lanes {
    main: spsc::Consumer<TxPacket>,
    jit: Option<spsc::Consumer<TxPacket>>,
}

/// The TX thread: wake on a boundary, emit what is due, count everything.
fn tx_loop(
    sockets: Vec<TxSocket>,
    timebase: Arc<dyn TimeBase>,
    lanes: Lanes,
    stats: Arc<TxStats>,
    counters: Arc<PacerCounters>,
    stop: Arc<AtomicBool>,
    config: TxLoopConfig,
) {
    let Lanes { main: queue, jit } = lanes;
    let mut pacer = BurstPacer::new(config.burst_period_ns, config.spin_margin_ns);
    counters
        .burst_period_ns
        .store(pacer.period_ns(), Ordering::Relaxed);
    counters
        .spin_margin_ns
        .store(pacer.spin_margin_ns(), Ordering::Relaxed);

    // The one packet that has been taken off the queue and turned out not
    // to be due yet. Holding it here is what lets the thread stop at the
    // first not-yet-due packet without a peek operation on the ring — and
    // it is the whole of this loop's steady-state state.
    let mut held: Option<TxPacket> = None;
    // The same, for the just-in-time lane (LAT-03): each lane is in
    // departure order on its own, so the head of each is all a merge needs.
    let mut held_jit: Option<TxPacket> = None;
    // Allocated here, before the first boundary, and reused for the life
    // of the thread — the hot path never allocates (conventions.md).
    let mut batch = BurstBatch::new();

    // How many boundaries lie between two scheduling-policy checks. One
    // Mach RPC a second is nothing against a thread making thousands of
    // syscalls in the same second, and a reservation the kernel revokes
    // mid-run is invisible at any coarser cadence — including the
    // startup-only read that was all this thread did before P-06.
    let bursts_per_check = (NS_PER_SEC / pacer.period_ns().max(1)).max(1);
    let mut bursts_since_check = 0u64;

    while !stop.load(Ordering::Acquire) {
        let wake = pacer.wait();

        counters.bursts.fetch_add(1, Ordering::Relaxed);
        if wake.missed_boundaries > 0 {
            counters
                .missed_boundaries
                .fetch_add(wake.missed_boundaries, Ordering::Relaxed);
        }
        if wake.sleep_skipped {
            counters.sleeps_skipped.fetch_add(1, Ordering::Relaxed);
        }
        counters
            .spin_iterations
            .fetch_add(wake.spin_iterations, Ordering::Relaxed);
        counters.spin_ns.fetch_add(wake.spin_ns, Ordering::Relaxed);

        bursts_since_check += 1;
        if bursts_since_check >= bursts_per_check {
            bursts_since_check = 0;
            counters.reservation_checks.fetch_add(1, Ordering::Relaxed);
            if sys::read_thread_reservation().is_none() {
                counters.reservation_lost.fetch_add(1, Ordering::Relaxed);
            }
        }
        let error_ns = wake.error_ns().unsigned_abs();
        counters
            .boundary_error_ns_total
            .fetch_add(error_ns, Ordering::Relaxed);
        counters
            .boundary_error_ns_max
            .fetch_max(error_ns, Ordering::Relaxed);

        // One clock read per burst, not per packet. Every packet in this
        // burst is timed from here: the burst boundary is when the burst
        // departed, and ADR 0008 clause 3 gives everything finer than that
        // to the NIC.
        let boundary = timebase.now();
        let horizon = MediaTime(boundary.0.saturating_add(config.burst_period_ns as i64));

        let emit = EmitContext {
            sockets: &sockets,
            boundary,
            late_threshold_ns: config.late_threshold_ns,
            stats: &stats,
            counters: &counters,
        };

        let emit_start = sys::raw_now();
        let mut sent = 0u64;
        for _ in 0..MAX_PACKETS_PER_BURST {
            if held.is_none() {
                held = queue.try_pop();
            }
            if let Some(jit) = &jit {
                if held_jit.is_none() {
                    held_jit = jit.try_pop();
                }
            }
            // Whichever lane's head departs first; the main queue on a tie,
            // so a lane-less sender behaves exactly as it always has.
            let lane = match (&held, &held_jit) {
                (Some(main), Some(late)) if late.depart < main.depart => &mut held_jit,
                (Some(_), _) => &mut held,
                (None, Some(_)) => &mut held_jit,
                (None, None) => break,
            };
            if lane.as_ref().is_some_and(|packet| packet.depart > horizon) {
                break;
            }
            let Some(packet) = lane.take() else {
                break;
            };
            batch.offer(packet, &emit);
            sent += 1;
        }
        // The burst ends, so the batch does. ADR 0008 clause 3 hands
        // spacing *within* a burst to the NIC, which is exactly what makes
        // grouping these packets free; holding one back for the next
        // boundary's company would be changing the pacing instead.
        batch.flush(&emit);
        let emit_ns = sys::raw_units_to_ns(sys::raw_now().saturating_sub(emit_start));
        counters.emit_ns_total.fetch_add(emit_ns, Ordering::Relaxed);
        counters.emit_ns_max.fetch_max(emit_ns, Ordering::Relaxed);
        if sent > 0 {
            counters.bursts_with_packets.fetch_add(1, Ordering::Relaxed);
            counters
                .burst_packets_max
                .fetch_max(sent, Ordering::Relaxed);
        }
    }

    // Shutdown: whatever is still queued was accepted and will not be
    // sent. Say so rather than letting the buffers quietly return to the
    // pool (packet-model.md rule 3).
    let mut abandoned = held.take().is_some() as u64 + held_jit.take().is_some() as u64;
    while queue.try_pop().is_some() {
        abandoned += 1;
    }
    if let Some(jit) = &jit {
        while jit.try_pop().is_some() {
            abandoned += 1;
        }
    }
    if abandoned > 0 {
        stats.drops_shutdown.fetch_add(abandoned, Ordering::Relaxed);
    }
}

/// Everything a flush needs beyond the packets themselves, gathered once
/// per burst so the batch's two entry points stay short.
struct EmitContext<'a> {
    sockets: &'a [TxSocket],
    /// The boundary this burst woke on: the departure time every packet
    /// in it is timed from.
    boundary: MediaTime,
    late_threshold_ns: u64,
    stats: &'a TxStats,
    counters: &'a PacerCounters,
}

/// The TX thread's batching state: packets taken off the queue, due now,
/// and not yet handed to the kernel.
///
/// One `sendmsg_x` names one descriptor, so a batch is a run of
/// consecutive packets on **one** flow; a packet for another flow flushes
/// what is pending first. At 1080p60 that costs nothing — a media flow
/// queues thousands of packets between the one RTCP report a second that
/// rides beside it.
struct BurstBatch {
    /// The datagrams, held by value across the syscall for two reasons:
    /// the kernel reads their buffers, and a datagram the kernel refuses
    /// still has to be counted before its buffer returns to the pool.
    packets: Vec<TxPacket>,
    /// The `msghdr_x` array those packets are described to the kernel in.
    scratch: SendBatch,
    /// Which flow `packets` are on, or `None` when there are none.
    flow: Option<FlowId>,
}

impl BurstBatch {
    fn new() -> Self {
        Self {
            packets: Vec::with_capacity(SEND_BATCH),
            scratch: SendBatch::new(SEND_BATCH),
            flow: None,
        }
    }

    /// Add one due packet, flushing first if it belongs to another flow or
    /// the batch is already full.
    fn offer(&mut self, packet: TxPacket, emit: &EmitContext<'_>) {
        if emit.sockets.get(packet.flow.0 as usize).is_none() {
            // A caller bug, counted rather than panicked (conventions.md)
            // and rather than silently dropped (packet-model.md rule 3).
            // Checked here so `flush` can index `sockets` directly.
            emit.stats
                .drops_unknown_flow
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.flow.is_some_and(|flow| flow != packet.flow) || self.packets.len() == SEND_BATCH {
            self.flush(emit);
        }
        self.flow = Some(packet.flow);
        self.scratch.set_buffer(self.packets.len(), &packet.data);
        self.packets.push(packet);
    }

    /// Hand everything pending to the kernel and account for all of it.
    ///
    /// # What a short batch is taken to mean
    ///
    /// `sendmsg_x` reports how many datagrams it took, never why it
    /// stopped, so the datagrams past that point carry no errno. They are
    /// counted as [`TxStatsSnapshot::drops_send_blocked`] — a full send
    /// buffer or interface queue is what makes a batch stop short in
    /// practice, and it is the same thing a per-packet `send` would have
    /// reported as `EWOULDBLOCK`. They are dropped rather than retried on
    /// the next boundary, exactly as one refused `send` was before:
    /// retrying would hold the queue behind a socket that may never
    /// drain, turning counted loss into an invisible stall.
    ///
    /// A hard error means the kernel took *none* of them, so the whole
    /// batch is attributed to that errno.
    fn flush(&mut self, emit: &EmitContext<'_>) {
        let count = self.packets.len();
        let Some(flow) = self.flow else {
            debug_assert_eq!(count, 0, "packets pending with no flow");
            return;
        };
        self.flow = None;
        if count == 0 {
            return;
        }
        // `offer` refused any packet whose flow has no socket, so this
        // index is in range for every packet that reached the batch.
        let socket = &emit.sockets[flow.0 as usize];
        emit.counters.send_calls.fetch_add(1, Ordering::Relaxed);

        let taken = match self.scratch.send(socket.fd(), count) {
            Ok(taken) => taken,
            Err(e) => {
                note_send_failure(emit.stats, &e, count as u64);
                self.packets.clear();
                return;
            }
        };

        for packet in &self.packets[..taken] {
            emit.stats.packets.fetch_add(1, Ordering::Relaxed);
            // A datagram send is all-or-nothing, so the bytes the kernel
            // took are the bytes we offered — the same number the old
            // per-packet `send` returned, without a per-packet result to
            // read it out of.
            emit.stats
                .bytes
                .fetch_add(packet.data.len() as u64, Ordering::Relaxed);
            note_lateness(
                emit.boundary,
                packet.depart,
                emit.late_threshold_ns,
                emit.stats,
            );
        }
        if taken < count {
            emit.stats
                .drops_send_blocked
                .fetch_add((count - taken) as u64, Ordering::Relaxed);
        }
        self.packets.clear();
    }
}

/// Count one packet's lateness, if it was late.
///
/// Timed from the **boundary its burst left on**, not from the moment its
/// own datagram was handed over: ADR 0008 clause 3 gives intra-burst
/// spacing to the NIC, so per-packet departure precision is not something
/// this design has to claim. Batching does not change that number — every
/// packet in a batch was already leaving on this boundary.
#[inline]
/// Account for a `send` that took none of the batch: which drop counter
/// it belongs to, and — when it is a real error — what the kernel said.
///
/// Extracted from [`Batch::flush`] so the accounting can be driven
/// directly by a test with a chosen errno, rather than only through a
/// socket that has to be made to fail. Nothing about the decision changed
/// when it moved.
fn note_send_failure(stats: &TxStats, e: &io::Error, count: u64) {
    // `ENOBUFS` is the interface queue's version of `EWOULDBLOCK` and
    // means the same thing to us: no room right now.
    let blocked = e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::ENOBUFS);
    if blocked {
        stats.drops_send_blocked.fetch_add(count, Ordering::Relaxed);
        return;
    }
    // The errno an evening of 2026-09-16 was spent deducing. `EPERM` here
    // is macOS Local Network privacy denying a detached process its LAN
    // traffic, and it is a different world from the `ENOBUFS` above —
    // but the count alone reads identically for both.
    //
    // Stored only on this branch: a blocked send is not a send *error*,
    // so a full queue must never overwrite a real cause that is still the
    // reason this stream is failing.
    if let Some(errno) = e.raw_os_error() {
        stats.last_send_errno.store(errno, Ordering::Relaxed);
    }
    stats.drops_send_error.fetch_add(count, Ordering::Relaxed);
}

fn note_lateness(boundary: MediaTime, depart: MediaTime, late_threshold_ns: u64, stats: &TxStats) {
    let late_ns = boundary.0.saturating_sub(depart.0);
    if late_ns > late_threshold_ns as i64 {
        let late_ns = late_ns as u64;
        stats.packets_late.fetch_add(1, Ordering::Relaxed);
        stats.late_ns_total.fetch_add(late_ns, Ordering::Relaxed);
        stats.late_ns_max.fetch_max(late_ns, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_derived_computation_budget_is_admissible() {
        // research/02's admission rule: 50 µs <= computation <= 50 ms, and
        // never more CPU than the period contains.
        for period_ns in [50_000u64, 100_000, 500_000, 1_000_000, 16_666_667] {
            let config = TxConfig::new(1024).with_burst_period_ns(period_ns);
            let computation = config.computation_ns();
            assert!(
                (MIN_COMPUTATION_NS..=MAX_COMPUTATION_NS).contains(&computation),
                "{period_ns} ns period derived a {computation} ns budget"
            );
            assert!(
                computation <= period_ns.max(MIN_COMPUTATION_NS),
                "{period_ns} ns period derived a {computation} ns budget, \
                 which is more CPU than the period contains"
            );
        }
    }

    #[test]
    fn an_explicit_computation_budget_is_taken_as_given() {
        let config = TxConfig::new(1024).with_computation_ns(123_456);
        assert_eq!(config.computation_ns(), 123_456);
    }

    #[test]
    fn the_default_lateness_threshold_is_one_burst_period() {
        let config = TxConfig::new(1024).with_burst_period_ns(250_000);
        assert_eq!(config.late_threshold(), 250_000);
        assert_eq!(config.with_late_threshold_ns(1_000).late_threshold(), 1_000);
    }

    /// **The instrument the 2026-09-16 bench day did not have.**
    ///
    /// That evening went into establishing that lab-brat's senders dying
    /// at ~1 s with millions of `drops_send_error` were macOS Local
    /// Network privacy, not an `en0` fault. The kernel had said so all
    /// along, in an errno nothing recorded.
    #[test]
    fn a_send_error_records_the_errno_the_kernel_gave() {
        let stats = TxStats::default();
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::EPERM), 7);

        let snap = stats.snapshot();
        assert_eq!(snap.drops_send_error, 7, "the whole batch is attributed");
        assert_eq!(snap.drops_send_blocked, 0, "this was not a full queue");
        assert_eq!(snap.last_send_errno, libc::EPERM);
        assert_eq!(
            snap.send_error_note().as_deref(),
            Some("Operation not permitted — check Local Network privacy"),
            "the one sentence that would have ended the bench day in minutes"
        );
    }

    /// **`ENOBUFS` is a full queue, not a send error**, and must leave the
    /// errno alone — otherwise a busy interface would overwrite the real
    /// cause of a failing stream with routine backpressure, which is the
    /// one way this field could mislead rather than inform.
    #[test]
    fn a_blocked_send_counts_separately_and_sets_no_errno() {
        let stats = TxStats::default();
        // First a real error, so there is something to be overwritten.
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::EPERM), 1);
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::ENOBUFS), 4);
        note_send_failure(
            &stats,
            &io::Error::new(io::ErrorKind::WouldBlock, "would block"),
            2,
        );

        let snap = stats.snapshot();
        assert_eq!(snap.drops_send_blocked, 6, "ENOBUFS and EWOULDBLOCK both");
        assert_eq!(snap.drops_send_error, 1, "only the EPERM was an error");
        assert_eq!(
            snap.last_send_errno,
            libc::EPERM,
            "a full queue must not overwrite the reason the stream is failing"
        );
    }

    /// The latest cause, not the first: a route that goes away after a
    /// permission problem is the live one, and it is what an operator
    /// looking at the line right now needs to see.
    #[test]
    fn the_errno_reported_is_the_most_recent_one() {
        let stats = TxStats::default();
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::EPERM), 1);
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::EHOSTUNREACH), 1);
        let snap = stats.snapshot();
        assert_eq!(snap.last_send_errno, libc::EHOSTUNREACH);
        assert_eq!(
            snap.send_error_note().as_deref(),
            Some("No route to host — check the interface and its subnet")
        );
    }

    /// A clean run says nothing, and an errno with no sentence of its own
    /// still reports its number — strictly more than the count alone said,
    /// which is the whole point, and cheaper than a table of `errno.h`
    /// nobody maintains.
    #[test]
    fn no_send_error_says_nothing_and_an_unlisted_one_says_its_number() {
        assert_eq!(TxStatsSnapshot::default().send_error_note(), None);

        let stats = TxStats::default();
        note_send_failure(&stats, &io::Error::from_raw_os_error(libc::EINVAL), 1);
        assert_eq!(
            stats.snapshot().send_error_note().as_deref(),
            Some(format!("errno {}", libc::EINVAL).as_str())
        );
    }

    /// Every errno the brief names has a sentence rather than a number —
    /// these are the ones a LAN send actually returns.
    #[test]
    fn every_lan_send_errno_reads_as_a_sentence() {
        for errno in [
            libc::EPERM,
            libc::EHOSTUNREACH,
            libc::EHOSTDOWN,
            libc::ENETDOWN,
            libc::EADDRNOTAVAIL,
        ] {
            let snap = TxStatsSnapshot {
                last_send_errno: errno,
                ..Default::default()
            };
            let note = snap
                .send_error_note()
                .expect("a non-zero errno says something");
            assert!(
                !note.starts_with("errno "),
                "errno {errno} fell through to the numbered fallback: {note}"
            );
        }
    }

    #[test]
    fn drops_count_only_what_the_sender_held_and_never_sent() {
        // The M2-09 placement rule, applied: an offer we refused and a
        // buffer that did not exist are not losses.
        let snapshot = TxStatsSnapshot {
            packets: 10,
            drops_send_blocked: 1,
            drops_send_error: 2,
            drops_unknown_flow: 3,
            drops_shutdown: 4,
            queue_full: 100,
            pool_exhausted: 200,
            ..Default::default()
        };
        assert_eq!(snapshot.drops(), 10);
        assert_eq!(snapshot.accepted(), 20);
    }

    #[test]
    fn lateness_reports_a_mean_only_when_something_was_late() {
        let none = TxStatsSnapshot::default();
        assert!(none.mean_late_ns().is_none());
        let some = TxStatsSnapshot {
            packets_late: 4,
            late_ns_total: 1_000,
            ..Default::default()
        };
        assert_eq!(some.mean_late_ns(), Some(250.0));
    }

    #[test]
    fn pacer_quality_is_undefined_before_the_first_boundary() {
        let empty = TxPacerSnapshot::default();
        assert!(empty.mean_boundary_error_ns().is_none());
        assert!(empty.emit_duty_cycle().is_none());
    }

    #[test]
    fn the_duty_cycle_is_emit_time_over_paced_time() {
        let snapshot = TxPacerSnapshot {
            burst_period_ns: 1_000_000,
            bursts: 1_000,
            emit_ns_total: 300_000_000,
            ..Default::default()
        };
        assert_eq!(snapshot.emit_duty_cycle(), Some(0.3));

        // A sender that missed half its boundaries spent the same emit
        // time over twice as much elapsed time, and must not report 60%.
        let behind = TxPacerSnapshot {
            burst_period_ns: 1_000_000,
            bursts: 500,
            missed_boundaries: 500,
            emit_ns_total: 300_000_000,
            ..Default::default()
        };
        assert_eq!(behind.emit_duty_cycle(), Some(0.3));
    }
}
