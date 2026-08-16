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

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{spawn_rx, BufferPool, RxSocket, RxSocketConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};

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

#[test]
fn steady_state_receive_allocates_nothing() {
    const WARMUP: usize = 16;
    const MEASURED: usize = 500;
    const LEN: usize = 1200;

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind");
    let target = socket.local_addr();
    let rx = spawn_rx(vec![socket], pool.clone(), timebase, 64).expect("spawn rx");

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
        "{allocations} heap allocations across {MEASURED} received packets — \
         something on the RX path is allocating per packet"
    );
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
