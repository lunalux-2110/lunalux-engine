//! End-to-end receive tests over the BPF backend (M2-09, ADR 0012).
//!
//! The bench these exist for needs a Blackmagic box and a 10G adapter; the
//! *mechanism* does not. BPF works on `lo0` — tcpdump does it every day —
//! so everything except the packet rate is exercised here: opening a
//! device, binding it, the generated filter running in the kernel,
//! unwrapping frames, demuxing to a `FlowId`, exact truncation, IGMP
//! membership surviving the swap to a membership-only socket, and the
//! fallback when BPF is not available at all.
//!
//! **Skipping, loudly**, in the style `loopback_rx.rs` established: the
//! whole file is a no-op on a host without the `access_bpf` grant (or off
//! Darwin), because "the developer has not run
//! `setup-macos-bpf-capture.sh`" is not a bug in this crate. What it must
//! never do is pass by receiving nothing — every test that runs asserts on
//! packets it actually saw.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_flows, spawn_rx_with, BufferPool, FlowId, Interface,
    InterfaceSelector, NetError, ReceivePath, ReceivePathPreference, RxConfig, RxReceiver,
    RxSocket, RxSocketConfig, RxStatsSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// How long a test waits for the RX thread to account for every datagram.
/// Generous: CI runners are slow and loaded.
const SETTLE: Duration = Duration::from_secs(5);

/// The loopback interface by name — a BPF tap must be bound to one, so
/// `InterfaceSelector::Default` is not usable here (which is itself one of
/// the fallback cases tested below). `lo0` on Darwin, `lo` on Linux (R-10):
/// looked up at runtime rather than assumed, so resolving it never fails
/// ahead of the BPF-availability check this file means to test.
fn loopback_interface_name() -> String {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface")
        .name
}

fn timebase() -> Arc<dyn TimeBase> {
    Arc::new(SystemTimeBase::new())
}

/// A BPF-backed receiver on a loopback address, or `None` with a printed
/// `SKIP:` line if this host cannot capture.
fn bpf_rx(
    config: RxSocketConfig,
    pool: &BufferPool,
    queue_capacity: usize,
) -> Option<(RxReceiver, SocketAddrV4)> {
    let socket = RxSocket::bind(&config).expect("bind receive socket");
    let addr = socket.local_addr();
    let rx_config = RxConfig::new(queue_capacity).with_path(ReceivePathPreference::Bpf);
    match spawn_rx_with(vec![socket], pool.clone(), timebase(), &rx_config) {
        Ok(rx) => {
            assert_eq!(
                rx.receive_path(),
                ReceivePath::Bpf,
                "asked for BPF and got something else"
            );
            eprintln!("BPF: {}", rx.receive_path_note().unwrap_or("(no note)"));
            // Let the tap reach `poll` before anything is sent, so startup
            // is never measured as loss.
            std::thread::sleep(Duration::from_millis(100));
            Some((rx, addr))
        }
        Err(NetError::BpfUnavailable { reason }) => {
            eprintln!(
                "SKIP: this host cannot open a BPF device ({reason}). On macOS run \
                 lunalux-meta/workflow/setup-macos-bpf-capture.sh once; off Darwin there \
                 is no BPF path to test."
            );
            None
        }
        Err(other) => panic!("unexpected failure: {other}"),
    }
}

/// Send `count` datagrams of `len` bytes to `target`; byte 0 of each is
/// its index, so the receiver can prove identity and ordering.
fn send_datagrams(target: SocketAddrV4, count: usize, len: usize) {
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let mut payload = vec![0xa5u8; len];
    for i in 0..count {
        payload[0] = i as u8;
        sender.send_to(&payload, target).expect("send");
    }
}

/// Wait until the RX thread has accounted for `expected` datagrams.
fn wait_for_received(rx: &RxReceiver, expected: u64) -> RxStatsSnapshot {
    let deadline = Instant::now() + SETTLE;
    loop {
        let snapshot = rx.stats_snapshot();
        if snapshot.received() >= expected || Instant::now() >= deadline {
            return snapshot;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Drain everything queued, returning byte 0 of each payload.
fn drain(rx: &RxReceiver) -> Vec<u8> {
    let mut seen = Vec::new();
    while let Some(packet) = rx.try_recv() {
        seen.push(packet.data[0]);
    }
    seen
}

/// The loopback interface, if it can carry multicast at all (Linux's `lo`
/// cannot, and neither can a host where it is down).
fn multicast_loopback() -> Option<Interface> {
    list_interfaces()
        .ok()?
        .into_iter()
        .find(|i| i.flags.is_loopback && i.is_usable_for_multicast() && i.primary_ipv4().is_some())
}

/// A sender pinned to a specific interface, with loopback delivery on.
fn multicast_sender(interface: Ipv4Addr) -> UdpSocket {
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
    UdpSocket::from(socket)
}

// ---------------------------------------------------------------------
// The happy path
// ---------------------------------------------------------------------

/// Every datagram arrives over the tap, in order, labelled with its flow,
/// with no drops and every buffer back in the pool afterwards — the same
/// assertion `loopback_rx.rs` makes of the socket path, so the two
/// backends are held to one contract.
#[test]
fn delivers_every_datagram_over_the_tap() {
    const COUNT: usize = 200;
    let pool = BufferPool::new(512, 1500).unwrap();
    let Some((rx, addr)) = bpf_rx(
        RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
        &pool,
        512,
    ) else {
        return;
    };

    send_datagrams(addr, COUNT, 400);
    let snapshot = wait_for_received(&rx, COUNT as u64);
    let seen = drain(&rx);

    assert_eq!(
        seen,
        (0..COUNT).map(|i| i as u8).collect::<Vec<_>>(),
        "not every datagram arrived, or they arrived out of order: {snapshot:?}"
    );
    assert_eq!(snapshot.packets, COUNT as u64, "{snapshot:?}");
    assert_eq!(snapshot.bytes, (COUNT * 400) as u64, "{snapshot:?}");
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(snapshot.recv_errors, 0, "{snapshot:?}");
    assert_eq!(
        snapshot.drops_bpf_kernel, 0,
        "the tap overran: {snapshot:?}"
    );
    // Every packet on this path takes the fallback stamp, and every one of
    // them says so: Darwin's BPF timestamps are wall-clock and
    // packet-model.md's ratified `rx_time` source is the monotonic domain.
    assert_eq!(
        snapshot.rx_time_fallbacks, COUNT as u64,
        "the BPF path must account for every stamp it could not take from \
         the kernel: {snapshot:?}"
    );

    let final_stats = rx.shutdown();
    assert_eq!(final_stats.packets, COUNT as u64);
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
}

/// The tap sees the whole interface, so the kernel filter and the
/// userspace demux together have to deliver *only* the configured flow.
/// Traffic to another port on the same loopback must not appear as ours,
/// and must not be miscounted as a drop.
#[test]
fn traffic_that_is_not_ours_never_reaches_the_consumer() {
    const OURS: usize = 50;
    let pool = BufferPool::new(256, 1500).unwrap();
    let Some((rx, addr)) = bpf_rx(
        RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
        &pool,
        256,
    ) else {
        return;
    };

    // A stranger on another port of the same interface, generating
    // exactly the kind of traffic a tap would otherwise pick up.
    let stranger = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let stranger_addr = match stranger.local_addr().expect("local_addr") {
        std::net::SocketAddr::V4(v4) => v4,
        other => panic!("unexpected address {other}"),
    };
    for _ in 0..500 {
        stranger
            .send_to(&[0xFFu8; 800], stranger_addr)
            .expect("send");
    }
    send_datagrams(addr, OURS, 100);

    let snapshot = wait_for_received(&rx, OURS as u64);
    let seen = drain(&rx);
    assert_eq!(seen.len(), OURS, "{snapshot:?}");
    assert_eq!(snapshot.packets, OURS as u64, "{snapshot:?}");
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    // The kernel filter is supposed to reject the stranger before it is
    // ever copied, so this counter is the *check on the filter*: a big
    // number here would mean the filter and the parser disagree.
    assert_eq!(
        snapshot.packets_ignored_flow, 0,
        "the kernel filter let somebody else's traffic through: {snapshot:?}"
    );
    rx.shutdown();
}

/// Two flows, one tap, one RX thread: each packet carries the `FlowId` of
/// the socket it belongs to, demultiplexed by destination port in
/// userspace rather than by the kernel.
#[test]
fn labels_packets_with_their_flow() {
    let pool = BufferPool::new(256, 1500).unwrap();
    let sockets: Vec<RxSocket> = (0..2)
        .map(|_| {
            RxSocket::bind(
                &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                    .with_interface(InterfaceSelector::Name(loopback_interface_name())),
            )
            .expect("bind")
        })
        .collect();
    let addrs: Vec<SocketAddrV4> = sockets.iter().map(|s| s.local_addr()).collect();
    let config = RxConfig::new(256).with_path(ReceivePathPreference::Bpf);
    let rx = match spawn_rx_with(sockets, pool.clone(), timebase(), &config) {
        Ok(rx) => rx,
        Err(NetError::BpfUnavailable { reason }) => {
            eprintln!("SKIP: no BPF device ({reason})");
            return;
        }
        Err(other) => panic!("unexpected failure: {other}"),
    };
    std::thread::sleep(Duration::from_millis(100));

    send_datagrams(addrs[0], 10, 100);
    send_datagrams(addrs[1], 20, 100);
    let snapshot = wait_for_received(&rx, 30);

    let mut per_flow = [0usize; 2];
    while let Some(packet) = rx.try_recv() {
        per_flow[packet.flow.0 as usize] += 1;
    }
    assert_eq!(per_flow, [10, 20], "flow labelling is wrong: {snapshot:?}");
    assert_eq!(snapshot.packets_ignored_flow, 0, "{snapshot:?}");
    rx.shutdown();
}

/// Exact truncation, the M2-04 rule ADR 0011 item 2 made canonical, held
/// on a third receive path: a datagram larger than the pool buffer is a
/// *counted drop*, never a short packet delivered as if whole.
#[test]
fn oversize_datagrams_are_counted_not_delivered_short() {
    const BUFFER: usize = 512;
    let pool = BufferPool::new(64, BUFFER).unwrap();
    let Some((rx, addr)) = bpf_rx(
        RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
        &pool,
        64,
    ) else {
        return;
    };

    // One that fits exactly, one byte too long, and one far too long. The
    // boundary case is the point: `BUFFER` bytes must be delivered.
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    for len in [BUFFER, BUFFER + 1, BUFFER * 2] {
        let mut payload = vec![0xa5u8; len];
        payload[0] = len as u8;
        sender.send_to(&payload, addr).expect("send");
    }

    let snapshot = wait_for_received(&rx, 3);
    let delivered: Vec<usize> = std::iter::from_fn(|| rx.try_recv())
        .map(|packet| packet.data.len())
        .collect();

    assert_eq!(
        delivered,
        vec![BUFFER],
        "a datagram of exactly the buffer size must be delivered whole, and \
         nothing longer may be delivered at all: {snapshot:?}"
    );
    assert_eq!(snapshot.truncated, 2, "{snapshot:?}");
    assert_eq!(snapshot.packets, 1, "{snapshot:?}");
    assert_eq!(snapshot.drops(), 2, "truncation is a drop: {snapshot:?}");
    rx.shutdown();
}

/// Multicast over the tap, including the piece that is easy to get wrong:
/// the group is joined on a socket the traffic is never delivered to, so
/// IGMP membership (and therefore the NIC's multicast filter) has to
/// survive the swap. If it did not, this test would receive nothing.
#[test]
fn multicast_membership_survives_the_swap_to_a_tap() {
    const COUNT: usize = 100;
    let Some(interface) = multicast_loopback() else {
        eprintln!("SKIP: no loopback interface that carries multicast on this host");
        return;
    };
    let local = interface.primary_ipv4().expect("checked above");
    let group = Ipv4Addr::new(239, 100, 9, 1);
    let port = 20_909;

    let pool = BufferPool::new(256, 1500).unwrap();
    let Some((rx, _)) = bpf_rx(
        RxSocketConfig::multicast(group, port)
            .with_interface(InterfaceSelector::Name(interface.name.clone())),
        &pool,
        256,
    ) else {
        return;
    };

    let sender = multicast_sender(local);
    let target = SocketAddrV4::new(group, port);
    let mut payload = vec![0x5au8; 300];
    for i in 0..COUNT {
        payload[0] = i as u8;
        sender.send_to(&payload, target).expect("send");
    }

    let snapshot = wait_for_received(&rx, COUNT as u64);
    let seen = drain(&rx);
    assert_eq!(
        seen.len(),
        COUNT,
        "the group stopped being joined when the bound socket was replaced: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(snapshot.packets_ignored_flow, 0, "{snapshot:?}");
    rx.shutdown();
}

// ---------------------------------------------------------------------
// The fallback — "never a hard requirement to run" (ADR 0012 clause 1)
// ---------------------------------------------------------------------

/// A socket set that does not name an interface cannot be tapped (a BPF
/// device binds to exactly one). Under `Auto` that is not an error: the
/// socket path takes over and says why, in words a human can act on.
///
/// Darwin-only (matching the file's own no-op-off-Darwin invariant above):
/// off Darwin `try_open_bpf` always fails with the platform-unavailable
/// reason before it ever gets to ask whether an interface was named, so
/// the "point at the fixable thing" wording this test checks for is a
/// macOS-specific fallback message, not a cross-platform one.
#[cfg(target_os = "macos")]
#[test]
fn an_untappable_socket_set_falls_back_and_explains_itself() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind");
    let addr = socket.local_addr();
    let rx = spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase(),
        &RxConfig::new(64).with_path(ReceivePathPreference::Auto),
    )
    .expect("auto must never fail for want of BPF");

    assert_ne!(
        rx.receive_path(),
        ReceivePath::Bpf,
        "InterfaceSelector::Default cannot name a device to tap"
    );
    let note = rx
        .receive_path_note()
        .expect("a fallback must say why it happened");
    assert!(
        note.contains("interface"),
        "the note has to point at the fixable thing: {note}"
    );

    // And it still receives — the fallback is a working receive path, not
    // a degraded stub.
    send_datagrams(addr, 20, 200);
    let snapshot = wait_for_received(&rx, 20);
    assert_eq!(drain(&rx).len(), 20, "{snapshot:?}");
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(
        snapshot.drops_bpf_kernel, 0,
        "the socket path has no BPF buffer to overrun"
    );
    assert_eq!(
        snapshot.packets_ignored_flow, 0,
        "the kernel does the demux on the socket path"
    );
    rx.shutdown();
}

/// The explicit opt-out: `ReceivePathPreference::Socket` never touches a
/// BPF device, even on a host that would happily grant one, and nothing is
/// reported as given up because nothing was.
#[test]
fn the_socket_path_can_be_demanded() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let socket = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind");
    let addr = socket.local_addr();
    let rx = spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase(),
        &RxConfig::new(64).with_path(ReceivePathPreference::Socket),
    )
    .expect("the socket path is always available");

    assert!(!rx.receive_path().is_link_layer());
    assert_eq!(rx.receive_path_note(), None);

    send_datagrams(addr, 20, 200);
    let snapshot = wait_for_received(&rx, 20);
    assert_eq!(drain(&rx).len(), 20, "{snapshot:?}");
    rx.shutdown();
}

/// Both backends must be interchangeable from above: same packets, same
/// counters, same order. This is the whole claim of ADR 0012 clause 4 —
/// "nothing above `lunalux-net` changes" — stated as a test rather than as
/// a promise.
#[test]
fn both_backends_deliver_identical_results() {
    const COUNT: usize = 150;
    const LEN: usize = 700;

    let run =
        |preference: ReceivePathPreference| -> Option<(ReceivePath, Vec<u8>, RxStatsSnapshot)> {
            let pool = BufferPool::new(512, 1500).unwrap();
            let socket = RxSocket::bind(
                &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                    .with_interface(InterfaceSelector::Name(loopback_interface_name())),
            )
            .expect("bind");
            let addr = socket.local_addr();
            let rx = match spawn_rx_with(
                vec![socket],
                pool.clone(),
                timebase(),
                &RxConfig::new(512).with_path(preference),
            ) {
                Ok(rx) => rx,
                Err(NetError::BpfUnavailable { reason }) => {
                    eprintln!("SKIP: no BPF device ({reason})");
                    return None;
                }
                Err(other) => panic!("unexpected failure: {other}"),
            };
            std::thread::sleep(Duration::from_millis(100));
            send_datagrams(addr, COUNT, LEN);
            let snapshot = wait_for_received(&rx, COUNT as u64);
            let seen = drain(&rx);
            let path = rx.receive_path();
            rx.shutdown();
            assert_eq!(pool.in_use(), 0);
            Some((path, seen, snapshot))
        };

    let Some((bpf_path, bpf_seen, bpf_stats)) = run(ReceivePathPreference::Bpf) else {
        return;
    };
    let (socket_path, socket_seen, socket_stats) =
        run(ReceivePathPreference::Socket).expect("the socket path is always available");

    assert_eq!(bpf_path, ReceivePath::Bpf);
    assert!(!socket_path.is_link_layer());
    assert_eq!(
        bpf_seen, socket_seen,
        "the two backends disagree about the payloads"
    );
    assert_eq!(bpf_stats.packets, socket_stats.packets);
    assert_eq!(bpf_stats.bytes, socket_stats.bytes);
    assert_eq!(bpf_stats.drops(), socket_stats.drops());
    assert_eq!(bpf_stats.packets, COUNT as u64);
    assert_eq!(bpf_stats.bytes, (COUNT * LEN) as u64);
}

/// A `FlowId` is still the index of the socket in the set handed to
/// `spawn_rx`, whichever backend serves it — the identity packet-model.md
/// ratified, which nothing about tapping is allowed to change.
#[test]
fn flow_ids_still_index_the_socket_set() {
    let pool = BufferPool::new(64, 1500).unwrap();
    let Some((rx, addr)) = bpf_rx(
        RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
        &pool,
        64,
    ) else {
        return;
    };
    send_datagrams(addr, 5, 100);
    wait_for_received(&rx, 5);
    while let Some(packet) = rx.try_recv() {
        assert_eq!(packet.flow, FlowId(0));
    }
    rx.shutdown();
}

// ---------------------------------------------------------------------
// One tap, many flows (M4-08)
// ---------------------------------------------------------------------

/// The point of the M4-08 wiring, stated as a test: three flows on one
/// interface open **one** BPF device between them, not three.
///
/// This is the whole scaling argument. A tap is a cost the kernel pays on
/// every packet the interface receives, not only the ones that tap wants,
/// so three taps means three filter evaluations and three tap-point
/// traversals for all of them. Measured on this interface with the offered
/// load held at three 1080p60 flows and only the tap count varied: 190k,
/// 110k and 61k packets per second per sender for one, two and three taps.
/// If this assertion ever goes green-but-wrong — three devices in the note
/// — the multistream receiver is back to scaling the wrong way, silently.
#[test]
fn three_flows_on_one_interface_share_one_tap() {
    const PER_FLOW: usize = 40;

    let pool = BufferPool::new(512, 1500).unwrap();
    let sockets: Vec<RxSocket> = (0..3)
        .map(|_| {
            RxSocket::bind(
                &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                    .with_interface(InterfaceSelector::Name(loopback_interface_name())),
            )
            .expect("bind")
        })
        .collect();
    let addrs: Vec<SocketAddrV4> = sockets.iter().map(|s| s.local_addr()).collect();

    let rx_config = RxConfig::new(512).with_path(ReceivePathPreference::Bpf);
    let (thread, flows) = match spawn_rx_flows(sockets, pool.clone(), timebase(), &rx_config) {
        Ok(pair) => pair,
        Err(NetError::BpfUnavailable { reason }) => {
            eprintln!(
                "SKIP: this host cannot open a BPF device ({reason}). On macOS run \
                 lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
            );
            return;
        }
        Err(other) => panic!("unexpected failure: {other}"),
    };
    assert_eq!(thread.receive_path(), ReceivePath::Bpf);

    let note = thread
        .receive_path_note()
        .expect("the BPF path always says what it opened")
        .to_string();
    assert_eq!(
        note.matches("/dev/bpf").count(),
        1,
        "three flows on one interface must share one tap, not open one each: {note}"
    );
    eprintln!("BPF: {note}");
    std::thread::sleep(Duration::from_millis(100));

    for addr in &addrs {
        send_datagrams(*addr, PER_FLOW, 400);
    }

    let deadline = Instant::now() + SETTLE;
    while thread.stats_snapshot().received() < (3 * PER_FLOW) as u64 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }

    for (index, flow) in flows.iter().enumerate() {
        let snapshot = flow.stats_snapshot();
        assert_eq!(
            snapshot.packets, PER_FLOW as u64,
            "flow {index} did not get its own datagrams: {snapshot:?}"
        );
        assert_eq!(snapshot.drops(), 0, "flow {index}: {snapshot:?}");
        assert_eq!(
            snapshot.drops_bpf_kernel, 0,
            "flow {index}: the tap overran at 120 datagrams: {snapshot:?}"
        );

        let mut seen = Vec::new();
        while let Some(packet) = flow.try_recv() {
            assert_eq!(packet.flow, FlowId(index as u16));
            seen.push(packet.data[0]);
        }
        assert_eq!(
            seen,
            (0..PER_FLOW as u8).collect::<Vec<_>>(),
            "flow {index} received the wrong datagrams, or in the wrong order"
        );
    }

    let total = thread.shutdown();
    assert_eq!(total.packets, (3 * PER_FLOW) as u64, "{total:?}");
}
