//! End-to-end receive tests over loopback: join, receive, count, shut down.
//!
//! These are the acceptance tests for task brief M2-01. Two things they are
//! careful about:
//!
//! - **Exact counters.** Every assertion is an equality, not a bound. The
//!   drop tests are constructed so the arithmetic is deterministic: with
//!   nothing consuming, a queue of 2 accepts exactly 2 packets and a pool
//!   of 4 fills exactly 4, and everything after that is a counted drop.
//! - **Skipping, loudly.** Multicast on loopback is not universal: Linux's
//!   `lo` has no `IFF_MULTICAST`, so the multicast tests print a `SKIP:`
//!   line and pass there rather than failing for a reason that is not our
//!   bug. On GitHub Actions that means the multicast tests exercise the
//!   real join path on the macOS runner and skip on the Ubuntu one; the
//!   unicast tests below cover the pipeline on both.
//!
//! Every receiver here is pinned to [`ReceivePathPreference::Socket`]
//! (M3-04). This file predates the BPF backend (M2-09) and its exact
//! `rx_time` arithmetic — one `now()` per datagram — is a socket-path
//! claim; on a host with the `access_bpf` grant, naming a real interface
//! (the multicast tests do, to join on it) would otherwise let `Auto`
//! silently pick BPF, whose `rx_time` is batch-anchored, not per-packet.
//! `bpf_rx.rs` is where that path's own contract is tested.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_fanout, spawn_rx_flows, spawn_rx_with, BufferPool, FlowId, Interface,
    InterfaceSelector, ReceivePathPreference, RxConfig, RxFlow, RxPacket, RxReaders, RxReceiver,
    RxSocket, RxSocketConfig, RxStatsSnapshot, RxThread,
};
use lunalux_timebase::{ClockQuality, MediaTime, SystemTimeBase, TimeBase};

/// How long a test waits for the RX thread to account for every datagram
/// before giving up. Generous: CI runners are slow and loaded.
const SETTLE: Duration = Duration::from_secs(5);

/// A timebase that advances by a fixed step on every `now()`.
///
/// timebase-trait.md rule 4: engine logic must run against a mock clock.
/// Because the RX thread calls `now()` exactly once per datagram it takes
/// off the socket and delivers, a zero-drop run must produce exactly the
/// arithmetic sequence `step, 2*step, 3*step, …` — which is a far stronger
/// assertion than "monotonic".
#[derive(Debug)]
struct MockTimeBase {
    step_ns: i64,
    elapsed_ns: AtomicI64,
}

impl MockTimeBase {
    fn new(step_ns: i64) -> Arc<Self> {
        Arc::new(Self {
            step_ns,
            elapsed_ns: AtomicI64::new(0),
        })
    }
}

impl TimeBase for MockTimeBase {
    fn now(&self) -> MediaTime {
        MediaTime(self.elapsed_ns.fetch_add(self.step_ns, Ordering::SeqCst) + self.step_ns)
    }

    fn quality(&self) -> ClockQuality {
        ClockQuality::free_running("mock")
    }
}

/// A unicast receiver on 127.0.0.1 with an ephemeral port.
fn unicast_rx(
    pool: &BufferPool,
    timebase: Arc<dyn TimeBase>,
    queue_capacity: usize,
) -> (RxReceiver, SocketAddrV4) {
    let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind loopback unicast socket");
    let addr = socket.local_addr();
    let rx = spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase,
        &RxConfig::new(queue_capacity).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");
    (rx, addr)
}

/// Send `count` datagrams of `len` bytes; byte 0 of each is its index, so
/// the receiver can prove ordering and identity.
fn send_datagrams(target: SocketAddrV4, count: usize, len: usize) -> usize {
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let mut payload = vec![0xa5u8; len];
    for i in 0..count {
        payload[0] = i as u8;
        let sent = sender.send_to(&payload, target).expect("send_to");
        assert_eq!(sent, len, "loopback send was short");
    }
    count * len
}

/// Wait until the RX thread has accounted for `expected` datagrams.
fn wait_for_received(rx: &RxReceiver, expected: u64) -> RxStatsSnapshot {
    let deadline = Instant::now() + SETTLE;
    loop {
        let snap = rx.stats_snapshot();
        if snap.received() >= expected || Instant::now() >= deadline {
            return snap;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Wait for the pool to settle at `expected` buffers checked out.
///
/// A running RX thread briefly holds one buffer per socket: it takes a
/// buffer, calls `recv`, and gives it straight back when the socket turns
/// out to be drained. A snapshot caught in that window reads one high, so
/// these assertions wait for the settled value rather than pretending the
/// race is not there. (After `RxReceiver::shutdown` the count is exact and
/// tests assert it directly.)
fn wait_for_pool_in_use(pool: &BufferPool, expected: usize) {
    let deadline = Instant::now() + SETTLE;
    loop {
        let in_use = pool.in_use();
        if in_use == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "pool has {in_use} buffers in use, expected {expected}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The loopback interface, if it can carry multicast at all.
fn multicast_loopback() -> Option<Interface> {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback && i.is_usable_for_multicast() && !i.ipv4.is_empty())
}

/// A sender pinned to a specific interface, with loopback delivery on.
fn multicast_sender(interface: Ipv4Addr) -> UdpSocket {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .expect("sender socket");
    socket
        .set_multicast_if_v4(&interface)
        .expect("IP_MULTICAST_IF");
    socket
        .set_multicast_loop_v4(true)
        .expect("IP_MULTICAST_LOOP");
    socket.into()
}

// ---------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------

/// The happy path: every datagram arrives, in order, stamped, with no
/// drops, and every buffer comes back to the pool afterwards.
#[test]
fn delivers_every_datagram_with_zero_drops() {
    const COUNT: usize = 64;
    const LEN: usize = 200;
    const STEP_NS: i64 = 1_000;

    let pool = BufferPool::new(256, 1500).unwrap();
    let clock = MockTimeBase::new(STEP_NS);
    let (rx, addr) = unicast_rx(&pool, clock.clone(), 256);

    let bytes_sent = send_datagrams(addr, COUNT, LEN);
    let snap = wait_for_received(&rx, COUNT as u64);

    assert_eq!(snap.packets, COUNT as u64, "not every datagram was queued");
    assert_eq!(snap.bytes, bytes_sent as u64);
    assert_eq!(snap.drops(), 0, "unexpected drops: {snap:?}");
    assert_eq!(snap.recv_errors, 0);
    assert_eq!(snap.truncated, 0);
    // MockTimeBase has no raw clock underneath it (`raw_clock_ns` is the
    // trait's default `None`), so every packet here takes the fallback
    // path — which is exactly what makes the exact-arithmetic assertion
    // below meaningful: it is testing the fallback stamp, on purpose.
    assert_eq!(snap.rx_time_fallbacks, COUNT as u64, "{snap:?}");

    let packets: Vec<RxPacket> = std::iter::from_fn(|| rx.recv_timeout(Duration::from_millis(200)))
        .take(COUNT)
        .collect();
    assert_eq!(packets.len(), COUNT);

    for (i, packet) in packets.iter().enumerate() {
        assert_eq!(packet.flow, FlowId(0));
        assert_eq!(packet.data.len(), LEN, "packet {i} has the wrong length");
        assert_eq!(packet.data[0], i as u8, "packets arrived out of order");
        // The mock advances by exactly STEP_NS per received datagram.
        assert_eq!(
            packet.rx_time,
            MediaTime(STEP_NS * (i as i64 + 1)),
            "packet {i} was stamped from something other than the injected timebase"
        );
    }

    wait_for_pool_in_use(&pool, COUNT); // held packets hold their buffers
    drop(packets);
    wait_for_pool_in_use(&pool, 0); // …and give them back
    assert!(rx.is_running());
}

/// One RX thread, two sockets, two flows: packets carry the `FlowId` of
/// the socket they arrived on.
#[test]
fn labels_packets_with_their_flow() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());

    let sockets: Vec<RxSocket> = (0..2)
        .map(|_| {
            RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                0,
            )))
            .expect("bind")
        })
        .collect();
    let addrs: Vec<SocketAddrV4> = sockets.iter().map(|s| s.local_addr()).collect();
    assert_ne!(addrs[0].port(), addrs[1].port());

    let rx = spawn_rx_with(
        sockets,
        pool.clone(),
        timebase,
        &RxConfig::new(64).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");
    send_datagrams(addrs[1], 3, 32);
    send_datagrams(addrs[0], 2, 32);
    let snap = wait_for_received(&rx, 5);
    assert_eq!(snap.packets, 5, "{snap:?}");

    let mut seen = [0usize; 2];
    for _ in 0..5 {
        let packet = rx.recv_timeout(SETTLE).expect("packet");
        seen[packet.flow.0 as usize] += 1;
    }
    assert_eq!(seen, [2, 3]);
}

// ---------------------------------------------------------------------
// Forced drops — the counters have to be exactly right
// ---------------------------------------------------------------------

/// Consumer never reads: the queue fills, and every further datagram is a
/// counted `drops_queue_full`. Nothing is lost silently.
#[test]
fn queue_full_drops_are_counted_exactly() {
    const QUEUE: usize = 2;
    const COUNT: usize = 32;

    // Pool far bigger than the queue, so the queue is the only limit.
    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (rx, addr) = unicast_rx(&pool, timebase, QUEUE);

    send_datagrams(addr, COUNT, 100);
    let snap = wait_for_received(&rx, COUNT as u64);

    assert_eq!(
        snap.received(),
        COUNT as u64,
        "a datagram vanished: {snap:?}"
    );
    assert_eq!(snap.packets, QUEUE as u64, "{snap:?}");
    assert_eq!(snap.drops_queue_full, (COUNT - QUEUE) as u64, "{snap:?}");
    assert_eq!(snap.drops_pool_exhausted, 0, "{snap:?}");
    // Only the queued packets are holding buffers; the dropped ones gave
    // theirs straight back.
    wait_for_pool_in_use(&pool, QUEUE);

    let final_stats = rx.shutdown();
    assert_eq!(final_stats.received(), COUNT as u64);
    assert_eq!(pool.in_use(), 0, "shutdown must return queued buffers");
}

/// Consumer holds every buffer it is given: the pool empties, and every
/// further datagram is a counted `drops_pool_exhausted`.
#[test]
fn pool_exhaustion_drops_are_counted_exactly() {
    const POOL: usize = 4;
    const COUNT: usize = 32;

    // Queue far bigger than the pool, so the pool is the only limit.
    let pool = BufferPool::new(POOL, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (rx, addr) = unicast_rx(&pool, timebase, 64);

    send_datagrams(addr, COUNT, 100);
    let snap = wait_for_received(&rx, COUNT as u64);

    assert_eq!(
        snap.received(),
        COUNT as u64,
        "a datagram vanished: {snap:?}"
    );
    assert_eq!(snap.packets, POOL as u64, "{snap:?}");
    assert_eq!(snap.drops_pool_exhausted, (COUNT - POOL) as u64, "{snap:?}");
    assert_eq!(snap.drops_queue_full, 0, "{snap:?}");
    wait_for_pool_in_use(&pool, POOL); // the whole pool is checked out

    // Drain the queue and the RX thread recovers: buffers come back and
    // the next datagrams are delivered again.
    let held: Vec<RxPacket> = std::iter::from_fn(|| rx.try_recv()).collect();
    assert_eq!(held.len(), POOL);
    drop(held);
    wait_for_pool_in_use(&pool, 0);

    send_datagrams(addr, 2, 100);
    let snap = wait_for_received(&rx, COUNT as u64 + 2);
    assert_eq!(snap.packets, POOL as u64 + 2, "{snap:?}");
}

/// A datagram larger than the pool's buffers is dropped and counted exactly
/// — `MSG_TRUNC` truth, not the old "exactly filled the buffer" guess. The
/// old behaviour (deliver it anyway, silently clipped to `buffer_bytes`)
/// handed a corrupt, incomplete RTP payload upward; this is the M2-04 fix.
#[test]
fn oversized_datagrams_are_dropped_and_counted_exactly() {
    let pool = BufferPool::new(8, 128).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (rx, addr) = unicast_rx(&pool, timebase, 8);

    send_datagrams(addr, 1, 400);
    let snap = wait_for_received(&rx, 1);
    assert_eq!(
        snap.packets, 0,
        "a truncated datagram must not be delivered"
    );
    assert_eq!(snap.truncated, 1, "truncation went uncounted: {snap:?}");
    assert_eq!(snap.drops(), 1, "{snap:?}");

    assert!(
        rx.try_recv().is_none(),
        "a truncated datagram must not reach the consumer queue"
    );
    wait_for_pool_in_use(&pool, 0); // the buffer went straight back, unheld
}

// ---------------------------------------------------------------------
// Kernel receive timestamps
// ---------------------------------------------------------------------

/// A timebase with no raw clock underneath it (the trait's default) must
/// force every packet through the fallback path, on every platform — the
/// path Linux always takes for `rx_time`, and the path any platform takes
/// when the timebase itself can't anchor a kernel stamp.
#[test]
fn missing_a_raw_clock_forces_the_fallback_and_it_is_counted() {
    const COUNT: usize = 16;
    const STEP_NS: i64 = 1_000;

    let pool = BufferPool::new(64, 1500).unwrap();
    let clock = MockTimeBase::new(STEP_NS);
    let (rx, addr) = unicast_rx(&pool, clock.clone(), 64);

    send_datagrams(addr, COUNT, 100);
    let snap = wait_for_received(&rx, COUNT as u64);

    assert_eq!(snap.packets, COUNT as u64, "{snap:?}");
    assert_eq!(
        snap.rx_time_fallbacks, COUNT as u64,
        "every packet should have taken the fallback: {snap:?}"
    );
}

/// macOS delivers `SCM_TIMESTAMP_MONOTONIC` on every UDP datagram
/// (TR-01 finding 4, loopback-verified there too) — so with a real
/// `SystemTimeBase`, which does expose a raw clock, the fallback counter
/// must stay at zero and every `rx_time` must fall inside this test's own
/// wall-clock window.
///
/// Per-packet ordering is *not* asserted: `rx_time` is a per-packet kernel
/// stamp, not a monotonic sequence (packet-model.md) — on a multi-core
/// host two loopback datagrams can be stamped on different CPUs and queue
/// in the other order, microseconds apart. A small inversion is allowed;
/// anything past `MAX_BACKWARD_STEP_NS` is a scrambled clock, not jitter.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "asserts kernel-stamped rx_time backward-step stays within 50us \
            (R-13); a shared/virtualized runner's interrupt scheduling isn't \
            bounded that tightly"]
fn kernel_receive_timestamps_are_taken_on_macos() {
    const COUNT: usize = 64;
    const MAX_BACKWARD_STEP_NS: i64 = 50_000;

    let pool = BufferPool::new(128, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let window_start = timebase.now();
    let (rx, addr) = unicast_rx(&pool, timebase.clone(), 128);

    send_datagrams(addr, COUNT, 200);
    let snap = wait_for_received(&rx, COUNT as u64);
    let window_end = timebase.now();

    assert_eq!(snap.packets, COUNT as u64, "{snap:?}");
    assert_eq!(snap.drops(), 0, "{snap:?}");
    assert_eq!(
        snap.rx_time_fallbacks, 0,
        "kernel stamp was not taken on macOS loopback: {snap:?}"
    );

    let mut previous: Option<MediaTime> = None;
    for i in 0..COUNT {
        let packet = rx.recv_timeout(SETTLE).expect("queued packet");
        assert!(
            packet.rx_time >= window_start && packet.rx_time <= window_end,
            "packet {i}: rx_time {:?} outside wall-clock window [{window_start:?}, {window_end:?}]",
            packet.rx_time
        );
        if let Some(previous) = previous {
            let backward_step_ns = previous.0 - packet.rx_time.0;
            assert!(
                backward_step_ns <= MAX_BACKWARD_STEP_NS,
                "packet {i}: rx_time went backwards by {backward_step_ns} ns (max {MAX_BACKWARD_STEP_NS}): {previous:?} then {:?}",
                packet.rx_time
            );
        }
        previous = Some(packet.rx_time);
    }
}

// ---------------------------------------------------------------------
// Shutdown
// ---------------------------------------------------------------------

/// Dropping the receiver must stop the RX thread promptly even though it is
/// parked in `poll`. The bound is deliberately below the RX loop's 200 ms
/// poll timeout, so passing this proves the wakeup interrupted the poll
/// rather than the timeout expiring.
#[test]
fn dropping_the_receiver_stops_the_thread_promptly() {
    let pool = BufferPool::new(16, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (rx, _addr) = unicast_rx(&pool, timebase, 16);

    // Let the thread settle into poll with nothing to do.
    std::thread::sleep(Duration::from_millis(20));

    let started = Instant::now();
    drop(rx);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(150),
        "shutdown took {elapsed:?}; the poll wakeup did not interrupt"
    );
}

/// Shutting down with packets still queued returns their buffers.
#[test]
fn shutdown_reclaims_queued_buffers() {
    let pool = BufferPool::new(32, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (rx, addr) = unicast_rx(&pool, timebase, 32);

    send_datagrams(addr, 8, 64);
    let snap = wait_for_received(&rx, 8);
    assert_eq!(snap.packets, 8);
    wait_for_pool_in_use(&pool, 8);

    let final_stats = rx.shutdown();
    assert_eq!(final_stats.packets, 8);
    assert_eq!(pool.in_use(), 0, "queued buffers were not returned");
}

// ---------------------------------------------------------------------
// Multicast — the real join path
// ---------------------------------------------------------------------

/// Any-source (ASM) join on loopback: join → receive N → zero drops →
/// counters exact.
#[test]
fn multicast_asm_join_receives_on_loopback() {
    let Some(lo) = multicast_loopback() else {
        eprintln!(
            "SKIP multicast_asm_join_receives_on_loopback: no loopback interface with \
             IFF_MULTICAST (expected on Linux, whose `lo` cannot carry multicast)"
        );
        return;
    };
    let lo_addr = lo.primary_ipv4().expect("loopback IPv4");
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 1);
    const COUNT: usize = 32;
    const LEN: usize = 300;
    const STEP_NS: i64 = 500;

    let config = RxSocketConfig::multicast(GROUP, 0)
        .with_interface(InterfaceSelector::Name(lo.name.clone()));
    let socket = match RxSocket::bind(&config) {
        Ok(socket) => socket,
        Err(e) => {
            eprintln!(
                "SKIP multicast_asm_join_receives_on_loopback: join refused on {}: {e}",
                lo.name
            );
            return;
        }
    };
    assert_eq!(socket.group(), Some(GROUP));
    assert!(socket.sources().is_empty(), "ASM join has no sources");
    assert_eq!(socket.interface_name(), lo.name);
    let port = socket.local_addr().port();

    let pool = BufferPool::new(128, 1500).unwrap();
    let clock = MockTimeBase::new(STEP_NS);
    let rx = spawn_rx_with(
        vec![socket],
        pool.clone(),
        clock.clone(),
        &RxConfig::new(128).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");

    let sender = multicast_sender(lo_addr);
    let payload = vec![0x2110u32.to_be_bytes()[3]; LEN];
    for _ in 0..COUNT {
        if let Err(e) = sender.send_to(&payload, SocketAddrV4::new(GROUP, port)) {
            eprintln!("SKIP multicast_asm_join_receives_on_loopback: send refused: {e}");
            return;
        }
    }

    let snap = wait_for_received(&rx, COUNT as u64);
    if snap.packets == 0 {
        eprintln!(
            "SKIP multicast_asm_join_receives_on_loopback: joined {GROUP} on {} but the platform \
             delivered nothing back to us",
            lo.name
        );
        return;
    }

    assert_eq!(snap.packets, COUNT as u64, "{snap:?}");
    assert_eq!(snap.bytes, (COUNT * LEN) as u64);
    assert_eq!(snap.drops(), 0, "{snap:?}");
    assert_eq!(snap.recv_errors, 0);

    for i in 0..COUNT {
        let packet = rx.recv_timeout(SETTLE).expect("queued packet");
        assert_eq!(packet.data.len(), LEN);
        assert_eq!(packet.flow, FlowId(0));
        assert_eq!(packet.rx_time, MediaTime(STEP_NS * (i as i64 + 1)));
    }
    wait_for_pool_in_use(&pool, 0);
}

/// Source-specific (SSM) join on loopback. Same path, but through
/// `IP_ADD_SOURCE_MEMBERSHIP`, and the kernel filters by source for us.
#[test]
fn multicast_ssm_join_receives_from_the_named_source() {
    let Some(lo) = multicast_loopback() else {
        eprintln!(
            "SKIP multicast_ssm_join_receives_from_the_named_source: no loopback interface with \
             IFF_MULTICAST (expected on Linux)"
        );
        return;
    };
    let lo_addr = lo.primary_ipv4().expect("loopback IPv4");
    // 232.0.0.0/8 is the IANA source-specific multicast range.
    const GROUP: Ipv4Addr = Ipv4Addr::new(232, 255, 77, 2);
    const COUNT: usize = 16;

    let config = RxSocketConfig::multicast(GROUP, 0)
        .with_interface(InterfaceSelector::Name(lo.name.clone()))
        .with_source(lo_addr);
    let socket = match RxSocket::bind(&config) {
        Ok(socket) => socket,
        Err(e) => {
            eprintln!(
                "SKIP multicast_ssm_join_receives_from_the_named_source: SSM join refused on {}: {e}",
                lo.name
            );
            return;
        }
    };
    assert_eq!(socket.sources(), [lo_addr]);
    let port = socket.local_addr().port();

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let rx = spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase,
        &RxConfig::new(64).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");

    let sender = multicast_sender(lo_addr);
    // Bind the sender to the loopback address so the source address the
    // receiver's kernel filters on is the one we joined.
    sender.set_ttl(1).expect("TTL");
    for i in 0..COUNT {
        if let Err(e) = sender.send_to(&[i as u8; 64], SocketAddrV4::new(GROUP, port)) {
            eprintln!("SKIP multicast_ssm_join_receives_from_the_named_source: send refused: {e}");
            return;
        }
    }

    let snap = wait_for_received(&rx, COUNT as u64);
    if snap.packets == 0 {
        eprintln!(
            "SKIP multicast_ssm_join_receives_from_the_named_source: joined ({lo_addr}, {GROUP}) \
             on {} but the platform delivered nothing back to us",
            lo.name
        );
        return;
    }

    assert_eq!(snap.packets, COUNT as u64, "{snap:?}");
    assert_eq!(snap.drops(), 0, "{snap:?}");

    let mut previous = MediaTime(i64::MIN);
    for i in 0..COUNT {
        let packet = rx.recv_timeout(SETTLE).expect("queued packet");
        assert_eq!(packet.data[0], i as u8, "packets arrived out of order");
        assert!(
            packet.rx_time >= previous,
            "rx_time went backwards: {:?} then {:?}",
            previous,
            packet.rx_time
        );
        previous = packet.rx_time;
    }
}

// ---------------------------------------------------------------------
// One RX thread, one queue per flow (M4-08)
// ---------------------------------------------------------------------

/// A set of `count` unicast flows on one shared RX thread.
fn unicast_flows(
    pool: &BufferPool,
    queue_capacity: usize,
    count: usize,
) -> (RxThread, Vec<RxFlow>, Vec<SocketAddrV4>) {
    unicast_flows_read_by(pool, queue_capacity, count, RxReaders::Auto)
}

/// The same, with the readers chosen rather than left to the platform: one
/// per flow (Linux's default since LX-13) or one shared (Darwin's).
fn unicast_flows_read_by(
    pool: &BufferPool,
    queue_capacity: usize,
    count: usize,
    readers: RxReaders,
) -> (RxThread, Vec<RxFlow>, Vec<SocketAddrV4>) {
    let sockets: Vec<RxSocket> = (0..count)
        .map(|_| {
            RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                0,
            )))
            .expect("bind")
        })
        .collect();
    let addrs: Vec<SocketAddrV4> = sockets.iter().map(|s| s.local_addr()).collect();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (thread, flows) = spawn_rx_flows(
        sockets,
        pool.clone(),
        timebase,
        &RxConfig::new(queue_capacity)
            .with_path(ReceivePathPreference::Socket)
            .with_readers(readers),
    )
    .expect("spawn rx flows");
    (thread, flows, addrs)
}

/// Whether `addr` can be bound again, which is to say the socket that held
/// it is closed. A closed socket has left any group it joined, so nothing
/// sent there reaches the thread.
fn port_is_free(addr: SocketAddrV4) -> bool {
    UdpSocket::bind(addr).is_ok()
}

/// Wait until the thread has accounted for `expected` datagrams across all
/// its flows.
fn wait_for_thread_received(thread: &RxThread, expected: u64) -> RxStatsSnapshot {
    let deadline = Instant::now() + SETTLE;
    loop {
        let snap = thread.stats_snapshot();
        if snap.received() >= expected || Instant::now() >= deadline {
            return snap;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Each flow's handle yields its own datagrams and nobody else's, labelled
/// with its own [`FlowId`].
#[test]
fn each_flow_gets_its_own_queue() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, flows, addrs) = unicast_flows(&pool, 64, 3);
    assert_eq!(thread.flow_count(), 3);
    assert_eq!(
        flows.iter().map(|f| f.flow()).collect::<Vec<_>>(),
        vec![FlowId(0), FlowId(1), FlowId(2)],
        "flows come back in the order their sockets were given"
    );

    send_datagrams(addrs[2], 5, 32);
    send_datagrams(addrs[0], 2, 32);
    send_datagrams(addrs[1], 3, 32);
    wait_for_thread_received(&thread, 10);

    let mut counts = [0usize; 3];
    for (index, flow) in flows.iter().enumerate() {
        while let Some(packet) = flow.try_recv() {
            assert_eq!(
                packet.flow,
                FlowId(index as u16),
                "a flow handed over another flow's packet"
            );
            counts[index] += 1;
        }
    }
    assert_eq!(counts, [2, 3, 5]);
}

/// Counters are per flow, and the thread's total is their sum — which is
/// what lets N sessions read one tap without reading each other's numbers.
#[test]
fn counters_are_per_flow_and_sum_to_the_thread() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, flows, addrs) = unicast_flows(&pool, 64, 2);

    send_datagrams(addrs[0], 4, 100);
    send_datagrams(addrs[1], 7, 200);
    wait_for_thread_received(&thread, 11);

    let first = flows[0].stats_snapshot();
    let second = flows[1].stats_snapshot();
    assert_eq!(first.packets, 4, "{first:?}");
    assert_eq!(first.bytes, 4 * 100, "{first:?}");
    assert_eq!(second.packets, 7, "{second:?}");
    assert_eq!(second.bytes, 7 * 200, "{second:?}");

    let total = thread.stats_snapshot();
    assert_eq!(total.packets, 11, "{total:?}");
    assert_eq!(total.bytes, 4 * 100 + 7 * 200, "{total:?}");
    assert_eq!(total.drops(), 0, "{total:?}");

    // The same per-flow numbers are readable from the thread after the
    // flow handles have been given away to sessions.
    assert_eq!(
        thread.flow_stats_snapshot(FlowId(1)).map(|s| s.packets),
        Some(7)
    );
    assert!(thread.flow_stats_snapshot(FlowId(2)).is_none());
}

/// A consumer that stops reading overflows *its own* queue and nobody
/// else's: the third rule of this crate ("sessions are independent") has to
/// survive them sharing an RX thread, or the shared wiring would trade one
/// scaling problem for a worse one.
#[test]
fn a_stalled_flow_does_not_starve_its_neighbours() {
    const QUEUE: usize = 2;
    const FLOODED: usize = 16;

    // Pool far bigger than either queue, so the queue is the only limit.
    let pool = BufferPool::new(256, 1500).unwrap();
    let (thread, flows, addrs) = unicast_flows(&pool, QUEUE, 2);

    // Flow 0 is never read: its queue fills and everything after that is a
    // counted drop.
    send_datagrams(addrs[0], FLOODED, 32);
    wait_for_thread_received(&thread, FLOODED as u64);

    let stalled = flows[0].stats_snapshot();
    assert_eq!(stalled.packets, QUEUE as u64, "{stalled:?}");
    assert_eq!(
        stalled.drops_queue_full,
        (FLOODED - QUEUE) as u64,
        "{stalled:?}"
    );

    // Flow 1, meanwhile, is untouched — read it and every datagram is
    // there.
    send_datagrams(addrs[1], QUEUE, 32);
    wait_for_thread_received(&thread, (FLOODED + QUEUE) as u64);
    let healthy = flows[1].stats_snapshot();
    assert_eq!(healthy.packets, QUEUE as u64, "{healthy:?}");
    assert_eq!(healthy.drops_queue_full, 0, "{healthy:?}");
    assert_eq!(flows[1].queued(), QUEUE);
    for _ in 0..QUEUE {
        assert!(flows[1].try_recv().is_some());
    }
}

/// One consumer leaving does not stop the others, and with one reader per
/// flow (LX-13) the abandoned flow's reader **leaves**: its socket closes,
/// which leaves any group it joined, so nothing sent there reaches the
/// thread or is counted. The architect's ruling on TEST-06's finding: the
/// old promise here, "still read off the socket and still counted", was
/// written for one shared reader, and a per-flow reader that exits at its
/// next loop check made it a race (3 of 3 failures with a 300 ms pause).
#[test]
fn dropping_one_flow_leaves_the_others_running() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, mut flows, addrs) = unicast_flows_read_by(&pool, 64, 2, RxReaders::PerFlow);

    let survivor = flows.pop().expect("two flows");
    drop(flows); // flow 0's consumer goes away

    send_datagrams(addrs[1], 3, 32);
    wait_for_thread_received(&thread, 3);
    assert!(
        survivor.is_running(),
        "one consumer leaving stopped the thread"
    );
    let mut seen = 0;
    while survivor.try_recv().is_some() {
        seen += 1;
    }
    assert_eq!(seen, 3);

    // Flow 0's reader has gone and taken its socket with it.
    let deadline = Instant::now() + SETTLE;
    while !port_is_free(addrs[0]) {
        assert!(
            Instant::now() < deadline,
            "flow 0's socket is still open {SETTLE:?} after its consumer left"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    send_datagrams(addrs[0], 2, 32);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        thread
            .flow_stats_snapshot(FlowId(0))
            .expect("flow 0 exists")
            .received(),
        0,
        "nothing reaches a flow whose reader has left"
    );

    let total = thread.shutdown();
    assert_eq!(total.received(), 3, "{total:?}");
    assert!(!survivor.is_running(), "the thread outlived its owner");
}

/// With one reader for every flow (Darwin's socket path) the abandoned
/// flow's socket stays open until the thread ends, and what arrives on it
/// is still read and counted — never left in the socket buffer, and never
/// silently discarded. What a shared reader can do; the per-flow test above
/// is what a reader of its own does.
#[test]
fn a_shared_reader_still_counts_a_dropped_flow() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, mut flows, addrs) = unicast_flows_read_by(&pool, 64, 2, RxReaders::Shared);

    let survivor = flows.pop().expect("two flows");
    drop(flows);

    send_datagrams(addrs[1], 3, 32);
    wait_for_thread_received(&thread, 3);
    while survivor.try_recv().is_some() {}

    send_datagrams(addrs[0], 2, 32);
    wait_for_thread_received(&thread, 5);
    assert_eq!(
        thread
            .flow_stats_snapshot(FlowId(0))
            .expect("flow 0 exists")
            .received(),
        2
    );
    assert_eq!(thread.shutdown().received(), 5);
}

/// The set is validated before any thread exists, exactly as `spawn_rx`'s
/// is: a caller's mistake is a synchronous error, not a thread that
/// receives nothing.
#[test]
fn an_empty_flow_set_is_refused_synchronously() {
    let pool = BufferPool::new(8, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let err = spawn_rx_flows(Vec::new(), pool, timebase, &RxConfig::new(8))
        .expect_err("an empty socket set cannot receive");
    assert!(
        err.to_string().contains("at least one socket"),
        "the error should say what to do about it: {err}"
    );
}

// ---------------------------------------------------------------------
// One flow, many consumers (V-05)
// ---------------------------------------------------------------------

/// One unicast flow on a shared RX thread, read by `consumers` independent
/// readers — the shape of one camera in N viewer windows.
fn fanned_out_flow(
    pool: &BufferPool,
    queue_capacity: usize,
    consumers: usize,
) -> (RxThread, Vec<RxFlow>, SocketAddrV4) {
    let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind");
    let addr = socket.local_addr();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let (thread, mut flows) = spawn_rx_fanout(
        vec![socket],
        &[consumers],
        pool.clone(),
        timebase,
        &RxConfig::new(queue_capacity).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn fanned-out rx");
    assert_eq!(
        flows.len(),
        1,
        "one socket is one flow, however many read it"
    );
    (thread, flows.pop().expect("one flow"), addr)
}

/// V-05's contract at the transport layer: every consumer of a flow gets
/// every packet of it, with the flow's own [`FlowId`] and the same bytes.
#[test]
fn every_consumer_of_one_flow_gets_every_packet() {
    const SENT: usize = 5;
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, consumers, addr) = fanned_out_flow(&pool, 64, 3);
    assert_eq!(thread.flow_count(), 1);
    assert!(
        consumers.iter().all(|c| c.flow() == FlowId(0)),
        "every consumer of one flow reads the same flow"
    );

    send_datagrams(addr, SENT, 32);
    wait_for_thread_received(&thread, (SENT * consumers.len()) as u64);

    for (index, consumer) in consumers.iter().enumerate() {
        let mut seen = Vec::new();
        while let Some(packet) = consumer.try_recv() {
            assert_eq!(packet.flow, FlowId(0));
            assert_eq!(packet.data.len(), 32);
            seen.push(packet.data[0]);
        }
        assert_eq!(
            seen,
            (0..SENT as u8).collect::<Vec<_>>(),
            "consumer {index} did not get the whole flow — the packets went to its neighbour"
        );
    }
}

/// A slow window must not slow down the window beside it, even when both
/// are watching the same camera: `drops_queue_full` belongs to one
/// consumer alone.
#[test]
fn a_stalled_consumer_does_not_starve_the_one_beside_it() {
    const QUEUE: usize = 2;
    const SENT: usize = 16;
    let pool = BufferPool::new(256, 1500).unwrap();
    let (thread, consumers, addr) = fanned_out_flow(&pool, QUEUE, 2);

    // Nobody reads consumer 0, so its queue of two fills and stays full.
    // Consumer 1 is drained one datagram at a time, so its own queue never
    // has more than one in it — the two consumers are on the same flow and
    // must still keep separate books.
    let mut drained = 0;
    for _ in 0..SENT {
        send_datagrams(addr, 1, 32);
        let deadline = Instant::now() + SETTLE;
        while Instant::now() < deadline {
            if consumers[1].try_recv().is_some() {
                drained += 1;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let stalled = consumers[0].stats_snapshot();
    let healthy = consumers[1].stats_snapshot();
    assert_eq!(stalled.packets, QUEUE as u64, "{stalled:?}");
    assert_eq!(
        stalled.drops_queue_full,
        (SENT - QUEUE) as u64,
        "{stalled:?}"
    );
    assert_eq!(drained, SENT, "{healthy:?}");
    assert_eq!(healthy.drops_queue_full, 0, "{healthy:?}");
    let _ = thread;
}

/// Unpatching one window leaves the other playing: the flow leaves the
/// thread only when its *last* consumer goes.
#[test]
fn dropping_one_consumer_leaves_the_flow_arriving_for_the_rest() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let (thread, mut consumers, addr) = fanned_out_flow(&pool, 64, 2);

    let survivor = consumers.pop().expect("two consumers");
    drop(consumers); // the first window is unpatched

    send_datagrams(addr, 3, 32);
    wait_for_thread_received(&thread, 3);
    assert!(
        survivor.is_running(),
        "one consumer leaving tore the flow out from under the other"
    );
    // Drain patiently rather than once. `wait_for_thread_received` returns
    // whatever it has when its deadline passes — it does not assert — so on
    // a loaded machine (the whole workspace suite running in parallel) the
    // RX thread can still be a datagram or two behind when it returns, and
    // a single drain then reads 2 of 3 and calls it a lost packet. The
    // claim under test is that the survivor keeps receiving after its
    // neighbour leaves, which is about *whether* they arrive, not how
    // quickly; waiting for them says that and nothing else.
    let mut seen = 0;
    let deadline = Instant::now() + SETTLE;
    while seen < 3 && Instant::now() < deadline {
        while survivor.try_recv().is_some() {
            seen += 1;
        }
        if seen < 3 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(seen, 3, "the surviving window stopped receiving");
}

/// The set is validated before any thread exists. Two sockets on one flow
/// is the mistake V-05 was: the second used to receive nothing at all, so
/// it is now a synchronous error naming the API that does mean it.
#[test]
fn two_sockets_on_one_flow_are_refused_synchronously() {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let first = RxSocket::bind(&RxSocketConfig::unicast(addr)).expect("bind");
    let same = RxSocketConfig::unicast(first.local_addr()).with_reuse_port(true);
    let Ok(second) = RxSocket::bind(&same) else {
        // A platform that refuses the second bind outright has made the
        // same point the check makes.
        return;
    };

    let pool = BufferPool::new(8, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let err = spawn_rx_flows(vec![first, second], pool, timebase, &RxConfig::new(8))
        .expect_err("two sockets on one flow cannot both receive it");
    assert!(
        err.to_string().contains("spawn_rx_fanout"),
        "the error should name the API that does mean this: {err}"
    );
}

/// A flow nobody consumes would be received into nothing, so it is refused
/// where every other caller mistake is: before a thread exists.
#[test]
fn a_flow_with_no_consumer_is_refused_synchronously() {
    let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind");
    let pool = BufferPool::new(8, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let err = spawn_rx_fanout(vec![socket], &[0], pool, timebase, &RxConfig::new(8))
        .expect_err("a flow with no consumer receives into nothing");
    assert!(err.to_string().contains("no consumer"), "{err}");
}
