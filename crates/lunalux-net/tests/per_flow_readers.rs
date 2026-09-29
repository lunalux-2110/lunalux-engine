//! LX-13: a reader per flow on the socket path.
//!
//! On the-brain a 2×2 wall of three converter feeds on one reader lost
//! 9–16 % of every tile, all of it to full socket buffers: one thread
//! cannot copy ~780,000 datagrams a second out of the kernel. The same
//! flows on a thread each lost nothing. [`RxReaders::PerFlow`] is that
//! shape inside one [`RxThread`], so nothing above `lunalux-net` changes.
//!
//! These run both shapes explicitly, on every platform, so the per-flow
//! code is exercised on the Mac as well as on Linux (where it is the
//! default and the rest of the suite runs it too).

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    BufferPool, FlowId, FlowJoin, InterfaceSelector, NetError, ReceivePathPreference, RxConfig,
    RxFlow, RxReaders, RxSocket, RxSocketConfig, RxThread,
};
use lunalux_ports::free_port;
use lunalux_timebase::{SystemTimeBase, TimeBase};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn socket_config(port: u16) -> RxSocketConfig {
    RxSocketConfig {
        bind: SocketAddrV4::new(HOST, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        recv_buffer_bytes: 1 << 20,
        reuse_port: true,
    }
}

fn join(port: u16) -> FlowJoin {
    FlowJoin {
        bind: SocketAddrV4::new(HOST, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
    }
}

/// A sender numbering every datagram, so a gap is detectable.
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

fn pump(flows: &[&RxFlow], seen: &mut [Vec<u32>], how_long: Duration) {
    let until = Instant::now() + how_long;
    while Instant::now() < until {
        for (index, flow) in flows.iter().enumerate() {
            drain(flow, &mut seen[index]);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn gaps(seen: &[u32]) -> Vec<(u32, u32)> {
    seen.windows(2)
        .filter(|pair| pair[1] != pair[0].wrapping_add(1))
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

fn spawn(ports: &[u16], readers: RxReaders, headroom: usize) -> (RxThread, Vec<RxFlow>) {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_readers(readers)
        .with_flow_headroom(headroom);
    let sockets = ports
        .iter()
        .map(|port| RxSocket::bind(&socket_config(*port)).expect("binds"))
        .collect();
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    lunalux_net::spawn_rx_flows(sockets, pool, timebase, &config).expect("the RX thread starts")
}

#[test]
fn per_flow_gives_each_flow_a_reader_and_shared_gives_them_one() {
    let ports = [free_port(), free_port(), free_port()];
    let (per_flow, _flows) = spawn(&ports, RxReaders::PerFlow, 0);
    assert_eq!(per_flow.reader_count(), 3, "three flows, three readers");
    per_flow.shutdown();

    let ports = [free_port(), free_port(), free_port()];
    let (shared, _flows) = spawn(&ports, RxReaders::Shared, 0);
    assert_eq!(shared.reader_count(), 1, "the pre-LX-13 shape: one reader");
    shared.shutdown();
}

/// Every flow's datagrams arrive whole and in order on its own reader, and
/// the thread's counters are every reader's added together.
#[test]
fn every_flow_arrives_whole_on_its_own_reader() {
    let ports = [free_port(), free_port(), free_port()];
    let (thread, flows) = spawn(&ports, RxReaders::PerFlow, 0);
    let blasts: Vec<Blast> = ports.iter().map(|port| Blast::start(*port)).collect();

    let refs: Vec<&RxFlow> = flows.iter().collect();
    let mut seen = vec![Vec::new(); 3];
    pump(&refs, &mut seen, Duration::from_millis(400));
    let sent: Vec<u32> = blasts.into_iter().map(Blast::finish).collect();
    pump(&refs, &mut seen, Duration::from_millis(200));

    for (index, flow) in seen.iter().enumerate() {
        assert!(!flow.is_empty(), "flow {index} received nothing");
        assert!(
            gaps(flow).is_empty(),
            "flow {index} has gaps on its own reader: {:?} ({} of {} sent)",
            gaps(flow),
            flow.len(),
            sent[index]
        );
    }

    let received: u64 = seen.iter().map(|flow| flow.len() as u64).sum();
    let totals = thread.stats_snapshot();
    assert_eq!(
        totals.packets, received,
        "the thread's count is every flow's, each counted once"
    );
    let loops = thread.loop_snapshot();
    assert!(
        loops.packets_read >= received,
        "the loop counters must add every reader's reads: {} read, {} received",
        loops.packets_read,
        received
    );
    thread.shutdown();
}

/// Every slot's reader starts with the thread, the headroom's included, so
/// a join starts nothing: it hands its socket to a reader already parked
/// in `poll` (MV-03: a join is an assignment). A flow leaving parks its
/// reader again, the next flow into that slot is read by it, and the
/// neighbour never notices any of it.
#[test]
fn every_slot_has_its_reader_and_a_join_starts_none() {
    let ports = [free_port(), free_port(), free_port()];
    let (mut thread, mut flows) = spawn(&ports[..1], RxReaders::PerFlow, 2);
    let first = flows.pop().expect("flow 0");
    assert_eq!(
        thread.reader_count(),
        3,
        "one flow and two slots of headroom"
    );

    let blast_a = Blast::start(ports[0]);
    let mut seen = [Vec::new(), Vec::new(), Vec::new()];
    pump(&[&first], &mut seen[..1], Duration::from_millis(200));

    let second = thread.join_flow(&join(ports[1])).expect("flow 1 joins");
    assert_eq!(second.flow(), FlowId(1));
    assert_eq!(thread.reader_count(), 3, "a join starts no reader");
    let blast_b = Blast::start(ports[1]);
    pump(
        &[&first, &second],
        &mut seen[..2],
        Duration::from_millis(300),
    );
    assert!(!seen[1].is_empty(), "the joined flow received nothing");
    blast_b.finish();

    drop(second);
    thread.leave_flow(FlowId(1)).expect("flow 1 leaves");
    let third = thread
        .join_flow(&join(ports[2]))
        .expect("a flow takes the retired slot");
    assert_eq!(third.flow(), FlowId(1), "the retired slot is reused");
    assert_eq!(
        thread.reader_count(),
        3,
        "a reused slot is read by the reader it already has"
    );
    let blast_c = Blast::start(ports[2]);
    let mut after = vec![Vec::new(), Vec::new()];
    pump(&[&first, &third], &mut after, Duration::from_millis(300));
    seen[0].append(&mut after[0]);
    seen[2].append(&mut after[1]);
    let sent = [blast_a.finish(), blast_c.finish()];
    let mut tail = vec![Vec::new(), Vec::new()];
    pump(&[&first, &third], &mut tail, Duration::from_millis(200));
    seen[0].append(&mut tail[0]);
    seen[2].append(&mut tail[1]);

    assert!(
        gaps(&seen[0]).is_empty(),
        "flow 0 lost datagrams while its neighbours came and went: {:?} ({} of {} sent)",
        gaps(&seen[0]),
        seen[0].len(),
        sent[0]
    );
    assert!(
        !seen[2].is_empty(),
        "the flow in the reused slot received nothing, so its parked reader never took it"
    );
    assert!(gaps(&seen[2]).is_empty(), "{:?}", gaps(&seen[2]));
    thread.shutdown();
}

/// A per-flow thread that opens with no flows has a reader parked for each
/// slot it may take, and the first join lands on the first of them — the
/// empty wall waiting for a route.
#[test]
fn an_empty_per_flow_thread_is_running_and_takes_its_first_join() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_readers(RxReaders::PerFlow)
        .with_flow_headroom(4)
        .with_tap_interface(Some(
            if cfg!(target_os = "macos") {
                "lo0"
            } else {
                "lo"
            }
            .to_string(),
        ));
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    let (mut thread, flows) = lunalux_net::spawn_rx_flows(Vec::new(), pool, timebase, &config)
        .expect("a thread with no flows opens");
    assert!(flows.is_empty());
    assert_eq!(
        thread.reader_count(),
        4,
        "a reader for each slot of headroom"
    );
    assert!(thread.is_running(), "an empty wall is open, not finished");

    let port = free_port();
    let blast = Blast::start(port);
    let joined = thread.join_flow(&join(port)).expect("the first join");
    assert_eq!(joined.flow(), FlowId(0));
    assert_eq!(thread.reader_count(), 4, "the join starts no reader");

    let mut seen = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    while seen.is_empty() && Instant::now() < until {
        drain(&joined, &mut seen);
        std::thread::sleep(Duration::from_millis(5));
    }
    blast.finish();
    assert!(!seen.is_empty(), "the first join received nothing");

    thread.shutdown();
}

/// Shutdown stops every reader, told together and joined after, so a
/// wall of many readers stops in about one reader's time.
#[test]
fn shutdown_stops_every_reader() {
    let ports = [free_port(), free_port(), free_port(), free_port()];
    let (thread, _flows) = spawn(&ports, RxReaders::PerFlow, 1);
    assert_eq!(
        thread.reader_count(),
        5,
        "four flows and a slot of headroom"
    );
    let started = Instant::now();
    let stopped = thread.shutdown();
    assert_eq!(stopped.packets, 0, "nothing was sent");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "five readers took {:?} to stop",
        started.elapsed()
    );
}

/// No headroom, no joins — on per-flow readers exactly as on one.
#[test]
fn a_per_flow_thread_without_headroom_refuses_a_join_by_name() {
    let ports = [free_port()];
    let (mut thread, _flows) = spawn(&ports, RxReaders::PerFlow, 0);
    match thread.join_flow(&join(free_port())) {
        Err(NetError::FlowJoinUnsupported) => {}
        other => panic!("expected FlowJoinUnsupported, got {other:?}"),
    }
    assert_eq!(thread.reader_count(), 1, "a refused join starts no reader");
    thread.shutdown();
}

/// Readers that share a small pool each take only their share of it for a
/// batch. Otherwise one reader can empty the pool mid-batch while another
/// discards its flow's datagrams for want of a buffer — which the shared
/// reader, reading one socket at a time, never could (LX-13: caught by
/// `loopback_rx::each_flow_gets_its_own_queue` on Linux).
#[test]
fn readers_sharing_a_small_pool_each_get_their_flows() {
    let ports = [free_port(), free_port(), free_port()];
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(64)
        .with_path(ReceivePathPreference::Socket)
        .with_readers(RxReaders::PerFlow);
    let sockets = ports
        .iter()
        .map(|port| RxSocket::bind(&socket_config(*port)).expect("binds"))
        .collect();
    let pool = BufferPool::new(64, 1500).expect("a small pool");
    let (thread, flows) =
        lunalux_net::spawn_rx_flows(sockets, pool, timebase, &config).expect("starts");

    let sender = UdpSocket::bind((HOST, 0)).expect("a sender");
    let sent = [5u32, 2, 3];
    for (port, count) in ports.iter().zip(sent) {
        for seq in 0..count {
            sender
                .send_to(&seq.to_be_bytes(), (HOST, *port))
                .expect("sends");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while thread.stats_snapshot().received() < 10 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let totals = thread.stats_snapshot();
    assert_eq!(
        totals.drops_pool_exhausted, 0,
        "a reader was starved of buffers by its neighbours: {totals:?}"
    );
    let counts: Vec<u32> = flows
        .iter()
        .map(|flow| {
            let mut seen = Vec::new();
            drain(flow, &mut seen);
            seen.len() as u32
        })
        .collect();
    assert_eq!(counts, sent);
    thread.shutdown();
}
