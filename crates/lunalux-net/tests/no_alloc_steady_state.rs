//! Proof, not assertion, for the hot-path rule "no per-packet heap
//! allocation in steady state" (conventions.md).
//!
//! This test binary installs a global allocator that counts every
//! allocation the *whole process* makes — the RX thread included, since it
//! has no allocator of its own. After a warm-up that lets every lazy
//! initialisation happen, the counter is read, several hundred datagrams
//! are pushed through the full path (socket → pool → queue → consumer →
//! buffer recycled), and the counter is read again. The delta must be zero.
//!
//! It lives in its own test binary because `#[global_allocator]` is
//! process-wide; the other tests should not pay for the counting.
//!
//! Both receive backends are held to it. The BPF path (M2-09) does more
//! work per packet than the socket path — it walks a chunk, unwraps
//! Ethernet/IPv4/UDP, demuxes and copies — and every piece of that had to
//! be written to touch nothing but preallocated scratch. A test is the
//! only way to know it stayed that way.
//!
//! The transmit path (M4-01) is held to the same rule from the other
//! direction: acquiring a buffer, filling it, queueing it, pacing to a
//! burst boundary and sending it must not allocate either. See
//! [`steady_state_transmit_allocates_nothing`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_with, spawn_tx, BufferPool, FlowId, InterfaceSelector, NetError,
    ReceivePath, ReceivePathPreference, RxConfig, RxSocket, RxSocketConfig, TxConfig, TxPacket,
    TxSocket, TxSocketConfig,
};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

// SAFETY: every method forwards to the system allocator with the same
// arguments and returns its result unchanged; the only addition is a
// relaxed counter bump, which allocates nothing itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The loopback interface, which a BPF tap has to be bound to by name.
/// `lo0` on Darwin, `lo` on Linux (R-10): looked up at runtime rather than
/// assumed. Called during setup, before allocation counting starts.
fn loopback_interface_name() -> String {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface")
        .name
}

/// Serializes the measurements against each other.
///
/// The allocation counter is *process-wide* — that is the whole point of
/// it — so two of these running at once measure each other's allocations
/// and the one that finishes second fails for a reason that has nothing
/// to do with the RX path. `cargo test` runs a binary's tests in parallel
/// by default, so this lock is what makes the file correct as written
/// rather than correct only with `--test-threads=1`.
static MEASUREMENT: Mutex<()> = Mutex::new(());

/// Poisoning is irrelevant — the lock guards a process, not data — so a
/// panicking measurement must not wedge the other one.
fn measurement_guard() -> MutexGuard<'static, ()> {
    MEASUREMENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn steady_state_receive_allocates_nothing() {
    measure(ReceivePathPreference::Socket).expect("the socket path is always available");
}

/// The same proof for the BPF backend, which does the parsing, demux and
/// copy the socket path gets from the kernel — all of it out of scratch
/// allocated before the loop.
#[test]
fn steady_state_bpf_receive_allocates_nothing() {
    if measure(ReceivePathPreference::Bpf).is_none() {
        eprintln!(
            "SKIP: this host cannot open a BPF device. On macOS run \
             lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
        );
    }
}

/// The same proof for the transmit path: a caller taking a pool buffer,
/// filling it, queueing a [`TxPacket`] and the TX thread pacing and
/// sending it, all with the allocator untouched.
///
/// The TX thread's own steady state is one packet of held-back state and a
/// pacer built before the first boundary; everything else it touches was
/// allocated by `spawn_tx`. Anything that allocates here allocates 259,000
/// times a second on a real 1080p60 sender.
#[test]
fn steady_state_transmit_allocates_nothing() {
    let _serialized = measurement_guard();

    const WARMUP: usize = 16;
    const MEASURED: usize = 500;
    const LEN: usize = 1200;
    // Short boundaries so 516 packets do not take a wall-clock age; this
    // measures allocation, not pacing.
    const BURST_NS: u64 = 200_000;

    // A real receiver on the other end, so the sends are the ordinary
    // path and not a socket writing into nowhere.
    let sink = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sink");
    sink.set_nonblocking(true).expect("O_NONBLOCK");
    let target = match sink.local_addr().expect("getsockname") {
        std::net::SocketAddr::V4(v4) => v4,
        other => panic!("loopback bound to {other}"),
    };

    let pool = BufferPool::new(64, 1500).unwrap();
    let socket = TxSocket::open(&TxSocketConfig::unicast(target)).expect("open send socket");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut tx = spawn_tx(
        vec![socket],
        pool.clone(),
        timebase,
        &TxConfig::new(64).with_burst_period_ns(BURST_NS),
    )
    .expect("spawn tx");

    // Warm up: the first packets pay for lazy initialisation in the TX
    // thread (its pacer, the timebase's cached mach ratio) and in this one.
    let mut sent = 0u64;
    let send_one = |tx: &mut lunalux_net::TxSender, sent: &mut u64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(mut buffer) = tx.acquire() {
                buffer.fill_mut()[..LEN].fill(0x5a);
                buffer.set_len(LEN);
                let packet = TxPacket {
                    // Due immediately: every boundary emits what it has.
                    data: buffer,
                    depart: MediaTime(0),
                    flow: FlowId(0),
                };
                if tx.try_send(packet).is_ok() {
                    *sent += 1;
                    return;
                }
            }
            assert!(Instant::now() < deadline, "the sender never drained");
            std::hint::spin_loop();
        }
    };

    for _ in 0..WARMUP {
        send_one(&mut tx, &mut sent);
    }
    while tx.stats_snapshot().accepted() < sent {
        std::hint::spin_loop();
    }

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    for _ in 0..MEASURED {
        send_one(&mut tx, &mut sent);
    }
    while tx.stats_snapshot().accepted() < sent {
        std::hint::spin_loop();
    }
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // Shut down first: with the TX thread joined, the pool accounting is
    // final and the counters cannot still be moving.
    let snapshot = tx.shutdown();
    assert_eq!(
        snapshot.packets,
        (WARMUP + MEASURED) as u64,
        "the measured run was not the clean path we think it was: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        allocations, 0,
        "{allocations} heap allocations across {MEASURED} transmitted packets —          something on the TX path is allocating per packet"
    );
}

/// Run the measurement over one backend. `None` means this host cannot
/// provide it — never a silent fallback, which would prove the wrong
/// path allocates nothing.
fn measure(preference: ReceivePathPreference) -> Option<()> {
    let _serialized = measurement_guard();

    const WARMUP: usize = 16;
    const MEASURED: usize = 500;
    const LEN: usize = 1200;

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let socket = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind");
    let target = socket.local_addr();
    let rx = match spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase,
        &RxConfig::new(64).with_path(preference),
    ) {
        Ok(rx) => rx,
        Err(NetError::BpfUnavailable { .. }) => return None,
        Err(other) => panic!("spawn rx: {other}"),
    };
    assert_eq!(
        rx.receive_path() == ReceivePath::Bpf,
        preference == ReceivePathPreference::Bpf,
        "this run measured a different backend than it asked for"
    );

    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let payload = vec![0x5au8; LEN];

    // Warm up: first packets pay for lazy initialisation in the RX thread
    // (its poll array, its discard buffer) and in this one.
    for _ in 0..WARMUP {
        sender.send_to(&payload, target).expect("send");
        recv_one(&rx);
    }

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    for _ in 0..MEASURED {
        sender.send_to(&payload, target).expect("send");
        recv_one(&rx);
    }
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // Shut down first: with the RX thread joined, the pool accounting is
    // final (a running thread briefly holds a buffer across each recv).
    let rx_path = rx.receive_path();
    let snapshot = rx.shutdown();
    assert_eq!(
        snapshot.received(),
        (WARMUP + MEASURED) as u64,
        "the measured run was not the clean path we think it was: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        allocations, 0,
        "{allocations} heap allocations across {MEASURED} received packets on \
         {:?} — something on the RX path is allocating per packet",
        rx_path
    );
    Some(())
}

/// Receive exactly one packet and drop it, returning its buffer to the
/// pool. Spins rather than sleeping so the whole test stays inside a
/// steady state.
fn recv_one(rx: &lunalux_net::RxReceiver) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if rx.try_recv().is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "packet never arrived");
        std::hint::spin_loop();
    }
}
