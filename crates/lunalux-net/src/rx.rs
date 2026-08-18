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

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_timebase::TimeBase;
use socket2::{Domain, Protocol, Socket, Type};

use crate::error::NetError;
use crate::iface::{InterfaceSelector, ResolvedInterface};
use crate::packet::{FlowId, RxPacket};
use crate::pool::{BufferPool, PoolBuf};
use crate::spsc;
use crate::sys::RxThreadPolicy;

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
/// syscall via [`crate::sys::RecvBatch`] (`recvmsg_x` on Darwin, a
/// `recvmsg` loop elsewhere), not one syscall per datagram. The fairness
/// property is unchanged — at most this many datagrams come off one socket
/// before the next gets a turn.
const RECV_BURST: usize = crate::sys::RECV_BATCH;

/// `poll` timeout. The wake socket makes shutdown immediate, so this is
/// only a backstop against a lost wakeup.
const POLL_TIMEOUT_MS: libc::c_int = 200;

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
}

impl RxStats {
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
        }
    }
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
    /// Datagrams stamped with a post-`recv` clock read because no kernel
    /// receive timestamp was available (wrong platform, or the control
    /// message was absent this time). Not a drop — the packet was
    /// delivered — but the honesty packet-model.md's `rx_time` decision
    /// asked for: without this counter, a fallback stamp is
    /// indistinguishable from a kernel one.
    pub rx_time_fallbacks: u64,
}

impl RxStatsSnapshot {
    /// Datagrams the RX thread took off the socket, delivered or not.
    pub fn received(&self) -> u64 {
        self.packets + self.drops_pool_exhausted + self.drops_queue_full + self.truncated
    }

    /// Datagrams received but not delivered. The number that matters.
    pub fn drops(&self) -> u64 {
        self.drops_pool_exhausted + self.drops_queue_full + self.truncated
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
    thread_policy: Option<RxThreadPolicy>,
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

    /// Which receive syscall the RX thread is actually using, for the
    /// record in a benchmark artifact.
    ///
    /// A runtime answer rather than a build-time one: Darwin's batched
    /// `recvmsg_x` is a semi-private call this crate falls back from
    /// permanently if a future macOS stops providing it, and the fallback
    /// costs one syscall per datagram instead of one per burst — a large
    /// enough throughput difference that a measurement which did not record
    /// which path it took cannot be interpreted.
    pub fn receive_path(&self) -> &'static str {
        crate::sys::RecvBatch::path()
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
    pub fn thread_policy(&self) -> Option<RxThreadPolicy> {
        self.thread_policy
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

/// Start the RX thread for `sockets`.
///
/// The thread owns the sockets for its lifetime, stamps every datagram with
/// `timebase`, and pushes into a queue holding `queue_capacity` packets
/// (rounded up to a power of two). Both the pool and the queue are bounded:
/// when either is exhausted the datagram is dropped and counted, and the
/// thread keeps reading — it never blocks on the consumer.
pub fn spawn_rx(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    queue_capacity: usize,
) -> Result<RxReceiver, NetError> {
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
    if queue_capacity == 0 {
        return Err(NetError::InvalidQueueCapacity);
    }

    let (producer, consumer) = spsc::channel::<RxPacket>(queue_capacity);
    let waker = Arc::new(Waker::new()?);
    let stats = Arc::new(RxStats::default());

    let thread_waker = Arc::clone(&waker);
    let thread_stats = Arc::clone(&stats);
    // The RX thread reports its own scheduling back before it starts
    // receiving, so `RxReceiver::thread_policy` is exact from the moment
    // `spawn_rx` returns rather than eventually-correct. One rendezvous at
    // startup, never touched again — this is not the hot path.
    let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<RxThreadPolicy>>(1);
    let thread = thread::Builder::new()
        .name("lunalux-rx".to_string())
        .spawn(move || {
            // Ask for a real-time reservation before touching a socket
            // (M2-06). Best-effort by design: a refusal leaves the thread
            // at default priority, which still receives correctly — it is
            // just easier for a busy machine to starve. What is actually
            // in force is read back and published for
            // [`RxReceiver::thread_policy`].
            let _ = policy_tx.send(crate::sys::elevate_receive_thread());
            rx_loop(
                sockets,
                pool,
                timebase,
                producer,
                thread_stats,
                thread_waker,
            );
        })
        .map_err(|source| NetError::SpawnRxThread { source })?;

    // A send error means the thread died before it could report; the
    // receiver below will see the disconnected queue and say so.
    let thread_policy = policy_rx.recv().unwrap_or(None);

    Ok(RxReceiver {
        queue: consumer,
        stats,
        waker,
        thread: Some(thread),
        thread_policy,
    })
}

/// The RX thread body. Everything it allocates, it allocates here, before
/// the loop.
fn rx_loop(
    sockets: Vec<RxSocket>,
    pool: BufferPool,
    timebase: Arc<dyn TimeBase>,
    queue: spsc::Producer<RxPacket>,
    stats: Arc<RxStats>,
    waker: Arc<Waker>,
) {
    let wake_slot = sockets.len();
    let mut fds: Vec<libc::pollfd> = sockets
        .iter()
        .map(|s| libc::pollfd {
            fd: s.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .chain(std::iter::once(libc::pollfd {
            fd: waker.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }))
        .collect();

    // Somewhere to throw datagrams that arrive with the pool empty. They
    // must still be read: leaving them in the socket buffer would keep the
    // fd readable and spin this loop at 100% CPU.
    let mut discard = vec![0u8; pool.buffer_bytes()];
    let mut wake_drain = [0u8; 64];
    // Control-message scratch space for the single-datagram `recvmsg` the
    // discard path still uses, reused across every socket.
    let mut cbuf = [0u8; crate::sys::CONTROL_BUF_LEN];
    // The batch machinery: message headers, iovecs and control areas for a
    // whole burst, plus somewhere to hold the pool buffers the kernel is
    // writing into. Both allocated once, here, and reused for the life of
    // the thread — `bufs` is emptied at the end of every drain but keeps
    // its capacity, so the hot path never allocates.
    let mut batch = crate::sys::RecvBatch::new(RECV_BURST);
    let mut bufs: Vec<PoolBuf> = Vec::with_capacity(RECV_BURST);

    while !waker.is_signalled() && !queue.is_disconnected() {
        for fd in fds.iter_mut() {
            fd.revents = 0;
        }
        // SAFETY: `fds` is a live, correctly sized array of `pollfd` whose
        // descriptors are owned by `sockets` and `waker`, both alive for
        // the whole loop. `poll` writes only `revents`.
        let ready =
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            stats.recv_errors.fetch_add(1, Ordering::Relaxed);
            break;
        }
        if ready == 0 {
            continue;
        }

        if fds[wake_slot].revents != 0 {
            while waker.socket.recv_from(&mut wake_drain).is_ok() {}
            if waker.is_signalled() {
                break;
            }
        }

        for (index, socket) in sockets.iter().enumerate() {
            if fds[index].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) == 0 {
                continue;
            }
            drain_socket(
                &socket.socket,
                FlowId(index as u16),
                &pool,
                timebase.as_ref(),
                &queue,
                &stats,
                &mut discard,
                &mut cbuf,
                &mut batch,
                &mut bufs,
            );
        }
    }
}

/// Read up to [`RECV_BURST`] datagrams from one socket, in one syscall
/// where the platform allows it.
///
/// The shape M2-06 arrived at: take as many pool buffers as the burst
/// wants, hand them all to the kernel at once, then place what came back
/// and give the surplus straight home. A batch that comes back short means
/// the socket is drained, which is the normal way a burst ends.
#[allow(clippy::too_many_arguments)]
fn drain_socket(
    socket: &UdpSocket,
    flow: FlowId,
    pool: &BufferPool,
    timebase: &dyn TimeBase,
    queue: &spsc::Producer<RxPacket>,
    stats: &RxStats,
    discard: &mut [u8],
    cbuf: &mut [u8],
    batch: &mut crate::sys::RecvBatch,
    bufs: &mut Vec<PoolBuf>,
) {
    let fd = socket.as_raw_fd();

    // Take what the pool can spare, up to a full burst.
    debug_assert!(bufs.is_empty(), "the previous drain left buffers behind");
    while bufs.len() < RECV_BURST {
        let Some(buf) = pool.acquire() else { break };
        bufs.push(buf);
    }
    if bufs.is_empty() {
        drain_to_discard(fd, stats, discard, cbuf);
        return;
    }

    for (slot, buf) in bufs.iter_mut().enumerate() {
        batch.set_buffer(slot, buf.fill_mut());
    }

    let count = match batch.recv(fd, bufs.len()) {
        Ok(count) => count,
        Err(e) => {
            // Nothing was written into any buffer; they all go home.
            bufs.clear();
            note_recv_error(&e, stats);
            return;
        }
    };

    for (slot, mut buf) in bufs.drain(..count).enumerate() {
        let received = batch.message(slot);

        if received.truncated {
            // The buffer we handed the kernel does not hold the whole
            // datagram; `buf` drops here and returns to the pool
            // untouched. Rule 3: every drop is counted. No `rx_time` to
            // stamp or fall back to either — a dropped datagram was never
            // delivered.
            stats.truncated.fetch_add(1, Ordering::Relaxed);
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
                stats.rx_time_fallbacks.fetch_add(1, Ordering::Relaxed);
                timebase.now()
            }
        };

        let len = received.len;
        buf.set_len(len);
        let packet = RxPacket {
            data: buf,
            rx_time,
            flow,
        };
        match queue.try_push(packet) {
            Ok(()) => {
                stats.packets.fetch_add(1, Ordering::Relaxed);
                stats.bytes.fetch_add(len as u64, Ordering::Relaxed);
            }
            Err(rejected) => {
                // Dropping the packet returns its buffer to the pool,
                // which is why the RX thread can keep going.
                drop(rejected);
                stats.drops_queue_full.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // Buffers the kernel had no datagram for. Returning them here rather
    // than holding them to the next round is what keeps `pool.in_use()`
    // meaning what the tests assert it means.
    bufs.clear();
}

/// The pool is empty and a datagram is waiting. Read it anyway so the
/// socket drains — leaving it would keep the fd readable and spin the loop
/// at 100% CPU — and count it as lost. The honest version of "we couldn't
/// keep up".
fn drain_to_discard(fd: std::os::fd::RawFd, stats: &RxStats, discard: &mut [u8], cbuf: &mut [u8]) {
    match crate::sys::recv(fd, discard, cbuf) {
        Ok(_) => {
            stats.drops_pool_exhausted.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => note_recv_error(&e, stats),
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

#[cfg(test)]
mod tests {
    use super::*;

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
        };
        assert_eq!(snap.drops(), 6, "truncated datagrams count as drops now");
        assert_eq!(snap.received(), 16);
    }
}
