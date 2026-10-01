//! MV-28 at the layer that owns it: **one flow, many consumers, while it
//! runs.**
//!
//! V-05 made one arriving stream feed several readers, but only when the
//! thread was spawned. A wall routed while it runs reached the same stream
//! a second time through [`RxThread::join_flow`], which opened a second
//! flow for it — and the BPF demux stops at the first route for a key, so
//! on a Mac the second tile received nothing (MV-26: 236 frames, then 0).
//! On the socket path a second unicast bind is refused or load-balanced.
//!
//! The contract these tests hold the thread to:
//!
//! - a join of a flow already on the thread is **one more consumer of it**:
//!   the same [`FlowId`], no slot spent, every packet to both;
//! - the consumer already reading does not lose a datagram when it does;
//! - a consumer leaving takes only itself off, and the flow's other
//!   consumers do not lose a datagram either (MV-03);
//! - the last consumer leaving retires the slot, as a leave always has.
//!
//! Sequence numbers rather than counts, as in `live_join.rs`: "the other
//! tile did not blink" is a claim about gaps.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    BufferPool, FlowJoin, InterfaceSelector, NetError, ReceivePath, ReceivePathPreference,
    RxConfig, RxFlow, RxReaders, RxSocket, RxSocketConfig, RxThread,
};
use lunalux_ports::free_port;
use lunalux_timebase::{SystemTimeBase, TimeBase};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// A sender that keeps a flow running until told to stop, numbering every
/// datagram so a gap is detectable.
struct Blast {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<u32>>,
}

impl Blast {
    fn start(port: u16) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let socket = UdpSocket::bind((HOST, 0)).expect("a sender socket");
            let mut seq: u32 = 0;
            let mut payload = [0u8; 256];
            while !flag.load(Ordering::Relaxed) {
                payload[..4].copy_from_slice(&seq.to_be_bytes());
                if socket.send_to(&payload, (HOST, port)).is_ok() {
                    seq = seq.wrapping_add(1);
                }
                std::thread::sleep(Duration::from_micros(300));
            }
            seq
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> u32 {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().expect("one finish").join().unwrap_or(0)
    }
}

impl Drop for Blast {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn drain(flow: &RxFlow, into: &mut Vec<u32>) {
    while let Some(packet) = flow.try_recv() {
        if packet.data.len() >= 4 {
            into.push(u32::from_be_bytes([
                packet.data[0],
                packet.data[1],
                packet.data[2],
                packet.data[3],
            ]));
        }
    }
}

fn gaps(seen: &[u32]) -> Vec<(u32, u32)> {
    seen.windows(2)
        .filter(|pair| pair[1] != pair[0].wrapping_add(1))
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

fn pump(flows: &[&RxFlow], seen: &mut [Vec<u32>], how_long: Duration) {
    let until = Instant::now() + how_long;
    while Instant::now() < until {
        for (index, flow) in flows.iter().enumerate() {
            drain(flow, &mut seen[index]);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Which backend a test runs on, and the interface its flow is joined on.
#[derive(Clone, Copy)]
enum Path {
    /// The socket backend with one reader for the thread.
    Sockets,
    /// The socket backend with a reader per flow slot (LX-13), Linux's
    /// default — where a consumer joins a reader of its own slot.
    SocketsPerFlow,
    /// The BPF backend on `lo0`: the one the MV-26 finding was on.
    #[cfg(target_os = "macos")]
    Bpf,
}

impl Path {
    fn interface(self) -> InterfaceSelector {
        match self {
            Path::Sockets | Path::SocketsPerFlow => InterfaceSelector::Default,
            #[cfg(target_os = "macos")]
            Path::Bpf => InterfaceSelector::Name("lo0".to_string()),
        }
    }

    fn config(self) -> RxConfig {
        let config = RxConfig::new(4096).with_flow_headroom(2);
        match self {
            Path::Sockets => config
                .with_path(ReceivePathPreference::Socket)
                .with_readers(RxReaders::Shared),
            Path::SocketsPerFlow => config
                .with_path(ReceivePathPreference::Socket)
                .with_readers(RxReaders::PerFlow),
            #[cfg(target_os = "macos")]
            Path::Bpf => config.with_path(ReceivePathPreference::Bpf),
        }
    }

    fn join(self, port: u16) -> FlowJoin {
        FlowJoin {
            bind: SocketAddrV4::new(HOST, port),
            interface: self.interface(),
            sources: Vec::new(),
        }
    }
}

/// A thread receiving one flow on `port` with `consumers` readers of it,
/// and room for two more flows — or `None`, said out loud, where this host
/// cannot open the backend asked for.
fn open(path: Path, port: u16, consumers: usize) -> Option<(RxThread, Vec<RxFlow>)> {
    let socket = RxSocket::bind(&RxSocketConfig {
        bind: SocketAddrV4::new(HOST, port),
        interface: path.interface(),
        sources: Vec::new(),
        recv_buffer_bytes: 1 << 20,
        reuse_port: true,
    })
    .expect("the flow binds");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    match lunalux_net::spawn_rx_fanout(vec![socket], &[consumers], pool, timebase, &path.config()) {
        Ok((thread, mut flows)) => {
            #[cfg(target_os = "macos")]
            if matches!(path, Path::Bpf) {
                assert_eq!(
                    thread.receive_path(),
                    ReceivePath::Bpf,
                    "asked for BPF and got something else, so this proves nothing about the tap"
                );
            }
            #[cfg(not(target_os = "macos"))]
            let _ = ReceivePath::Bpf;
            // The thread has to be in `poll` before anything is sent, or
            // startup is measured as loss.
            std::thread::sleep(Duration::from_millis(150));
            Some((thread, flows.pop().expect("one flow")))
        }
        Err(NetError::BpfUnavailable { reason }) => {
            eprintln!(
                "SKIP: this host cannot open a BPF device ({reason}). MV-28's fan-out was NOT \
                 checked on the backend a Mac wall uses — run \
                 lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
            );
            None
        }
        Err(other) => panic!("unexpected failure: {other}"),
    }
}

/// **The brief's test, at this layer**: a flow with one consumer; a
/// second consumer joins it while it runs; both receive every datagram;
/// the first leaves; the second is unaffected; the second leaves and the
/// slot comes back.
fn a_second_consumer_joins_a_running_flow_and_outlives_the_first(path: Path) {
    let port = free_port();
    let Some((mut thread, mut consumers)) = open(path, port, 1) else {
        return;
    };
    let first = consumers.pop().expect("one consumer");
    let headroom = thread.join_headroom();

    let blast = Blast::start(port);
    let mut seen = vec![Vec::new(), Vec::new()];
    pump(&[&first], &mut seen, Duration::from_millis(300));
    assert!(
        !seen[0].is_empty(),
        "the flow was not arriving before the join"
    );
    let before_join = seen[0].len();

    // **The second tile is patched to the same source.**
    let joined_at = Instant::now();
    let second = thread
        .join_flow(&path.join(port))
        .expect("a second tile joins a flow that is already running");
    let join_took = joined_at.elapsed();

    assert_eq!(
        second.flow(),
        first.flow(),
        "a second join of a running flow must be a consumer of it, not a second flow — the BPF \
         demux stops at the first route for a key, so a second flow never receives"
    );
    assert_ne!(second.consumer(), first.consumer());
    assert_eq!(thread.flow_count(), 1, "no second flow slot was opened");
    assert_eq!(
        thread.join_headroom(),
        headroom,
        "a second consumer spends no slot of the wall's headroom"
    );

    pump(&[&first, &second], &mut seen, Duration::from_millis(400));
    let before_leave = [seen[0].len(), seen[1].len()];

    // **Tile 1 is unpatched.**
    thread
        .leave_consumer(first.flow(), first.consumer())
        .expect("one consumer leaves");
    assert_eq!(
        thread.join_headroom(),
        headroom,
        "the flow still has a consumer, so its slot is still in use"
    );
    pump(&[&first, &second], &mut seen, Duration::from_millis(400));

    let sent = blast.finish();
    pump(&[&first, &second], &mut seen, Duration::from_millis(150));

    eprintln!(
        "  fan-out: consumer 1 {} datagrams ({before_join} before the join); consumer 2 joined \
         in {:.3} ms and received {} ({} before consumer 1 left); {sent} sent",
        seen[0].len(),
        join_took.as_secs_f64() * 1000.0,
        seen[1].len(),
        before_leave[1],
    );

    let holes = gaps(&seen[0]);
    assert!(
        holes.is_empty(),
        "the first consumer lost datagrams when a second joined its flow: {holes:?}"
    );
    assert!(
        before_leave[0] > before_join,
        "the first consumer stopped receiving when the second joined"
    );
    assert!(
        before_leave[1] > 0,
        "the second consumer received nothing — the MV-26 finding exactly"
    );
    let holes = gaps(&seen[1]);
    assert!(
        holes.is_empty(),
        "the second consumer lost datagrams, across its join or across the first one leaving: \
         {holes:?}"
    );
    assert!(
        seen[1].len() > before_leave[1],
        "the second consumer stopped receiving when the first left (MV-03)"
    );
    // The first really left: nothing reached it after its leave settled.
    // Its lane goes on the RX thread's next pass, so a datagram or two in
    // flight is allowed; a few hundred more is a leave that did nothing.
    let after_leave = seen[0].len() - before_leave[0];
    assert!(
        after_leave < 20,
        "{after_leave} datagrams reached a consumer that had left, so the leave did nothing"
    );

    // **The last consumer leaving retires the slot**, as it always has.
    thread
        .leave_consumer(second.flow(), second.consumer())
        .expect("the last consumer leaves");
    assert_eq!(
        thread.join_headroom(),
        headroom.map(|room| room + 1),
        "the flow's last consumer leaving gives its slot back"
    );
    thread.shutdown();
}

#[test]
fn on_the_socket_path_a_second_consumer_joins_a_running_flow() {
    a_second_consumer_joins_a_running_flow_and_outlives_the_first(Path::Sockets);
}

#[test]
fn with_a_reader_per_flow_a_second_consumer_joins_a_running_flow() {
    a_second_consumer_joins_a_running_flow_and_outlives_the_first(Path::SocketsPerFlow);
}

#[cfg(target_os = "macos")]
#[test]
fn on_a_bpf_tap_a_second_consumer_joins_a_running_flow() {
    a_second_consumer_joins_a_running_flow_and_outlives_the_first(Path::Bpf);
}

/// A flow fanned out **at spawn** — two tiles of one source when the wall
/// opened — loses one consumer and keeps the other. Before MV-28 the only
/// leave was the whole flow's, so unpatching either tile took the picture
/// off both.
fn a_consumer_from_spawn_leaves_without_taking_its_neighbour(path: Path) {
    let port = free_port();
    let Some((mut thread, mut consumers)) = open(path, port, 2) else {
        return;
    };
    let second = consumers.pop().expect("two consumers");
    let first = consumers.pop().expect("two consumers");
    let headroom = thread.join_headroom();

    let blast = Blast::start(port);
    let mut seen = vec![Vec::new(), Vec::new()];
    pump(&[&first, &second], &mut seen, Duration::from_millis(300));
    let before = seen[1].len();
    assert!(before > 0, "the fanned-out flow was not arriving");

    thread
        .leave_consumer(first.flow(), first.consumer())
        .expect("one tile of two leaves");
    pump(&[&first, &second], &mut seen, Duration::from_millis(300));
    blast.finish();
    pump(&[&first, &second], &mut seen, Duration::from_millis(150));

    assert!(
        gaps(&seen[1]).is_empty(),
        "the remaining tile lost datagrams when its neighbour left: {:?}",
        gaps(&seen[1])
    );
    assert!(
        seen[1].len() > before,
        "the remaining tile stopped receiving when its neighbour left"
    );
    assert_eq!(thread.join_headroom(), headroom, "the flow is still in use");
    thread.shutdown();
}

#[test]
fn on_the_socket_path_a_fanned_out_tile_leaves_alone() {
    a_consumer_from_spawn_leaves_without_taking_its_neighbour(Path::Sockets);
}

#[cfg(target_os = "macos")]
#[test]
fn on_a_bpf_tap_a_fanned_out_tile_leaves_alone() {
    a_consumer_from_spawn_leaves_without_taking_its_neighbour(Path::Bpf);
}

/// Ten tiles patched onto a running flow and off it again leave the
/// thread as they found it: one flow, the same headroom, and the tile that
/// stayed throughout never missing a datagram.
#[test]
fn ten_consumers_joining_and_leaving_leak_nothing() {
    let path = Path::Sockets;
    let port = free_port();
    let Some((mut thread, mut consumers)) = open(path, port, 1) else {
        return;
    };
    let staying = consumers.pop().expect("one consumer");
    let headroom = thread.join_headroom();

    let blast = Blast::start(port);
    let mut seen = vec![Vec::new(), Vec::new()];
    for round in 0..10 {
        let visitor = thread
            .join_flow(&path.join(port))
            .unwrap_or_else(|e| panic!("round {round}: a consumer joins: {e}"));
        pump(&[&staying, &visitor], &mut seen, Duration::from_millis(30));
        thread
            .leave_consumer(visitor.flow(), visitor.consumer())
            .unwrap_or_else(|e| panic!("round {round}: the consumer leaves: {e}"));
        pump(&[&staying], &mut seen, Duration::from_millis(10));
        assert_eq!(
            thread.flow_count(),
            1,
            "round {round}: a flow slot was opened"
        );
        assert_eq!(
            thread.join_headroom(),
            headroom,
            "round {round}: the headroom moved"
        );
    }
    blast.finish();
    pump(&[&staying], &mut seen, Duration::from_millis(150));

    assert!(!seen[0].is_empty());
    assert!(
        gaps(&seen[0]).is_empty(),
        "the tile that stayed lost datagrams across ten patches beside it: {:?}",
        gaps(&seen[0])
    );
    assert!(
        !seen[1].is_empty(),
        "no visiting consumer received anything, so nothing here was a fan-out"
    );
    thread.shutdown();
}

/// One flow is one membership: a join of the same destination asking for
/// different SSM sources would be shown the running flow's sources, so it
/// is refused by name — before anything is bound.
#[test]
fn a_join_of_a_running_flow_with_other_sources_is_refused_by_name() {
    let port = free_port();
    let Some((mut thread, _consumers)) = open(Path::Sockets, port, 1) else {
        return;
    };
    let mut join = Path::Sockets.join(port);
    join.sources = vec![Ipv4Addr::new(10, 0, 0, 9)];
    match thread.join_flow(&join) {
        Err(NetError::FlowJoinSourcesDiffer { .. }) => {}
        other => panic!("expected FlowJoinSourcesDiffer, got {other:?}"),
    }
    assert_eq!(thread.flow_count(), 1);
    thread.shutdown();
}
