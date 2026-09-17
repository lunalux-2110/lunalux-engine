//! MV-03's contract at the layer that owns it: a flow joins and leaves a
//! **running** RX thread, and the flows already on it never notice.
//!
//! MV-01 could only change what a multiviewer was receiving by building a
//! second engine and swapping — so every tile went dark for a moment, and
//! for that moment two taps existed. The reason was that `lunalux-net` had
//! no way to say "also receive this". These tests are that way, and the
//! property they hold it to is the one the brief cares about: **zero
//! disturbance to the neighbours**, checked per flow, by sequence number,
//! across the patch window.
//!
//! Sequence numbers rather than counts: a flow that lost a datagram in the
//! middle and gained one at the end has the same count and a different
//! picture, and "the other tiles did not blink" is a claim about gaps.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    BufferPool, FlowId, FlowJoin, InterfaceSelector, ReceivePathPreference, RxConfig, RxFlow,
    RxSocket, RxSocketConfig,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn free_port() -> u16 {
    let probe = UdpSocket::bind((HOST, 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    port
}

fn socket_config(port: u16) -> RxSocketConfig {
    RxSocketConfig {
        bind: SocketAddrV4::new(HOST, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        recv_buffer_bytes: 1 << 20,
        reuse_port: true,
    }
}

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

/// Everything a flow delivered, as sequence numbers in arrival order.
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

/// Where a run of sequence numbers is not contiguous.
fn gaps(seen: &[u32]) -> Vec<(u32, u32)> {
    seen.windows(2)
        .filter(|pair| pair[1] != pair[0].wrapping_add(1))
        .map(|pair| (pair[0], pair[1]))
        .collect()
}

/// Read both flows for a while, so that whatever is being measured has
/// real traffic under it rather than an idle thread.
fn pump(flows: &[&RxFlow], seen: &mut [Vec<u32>], how_long: Duration) {
    let until = Instant::now() + how_long;
    while Instant::now() < until {
        for (index, flow) in flows.iter().enumerate() {
            drain(flow, &mut seen[index]);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_flow_joining_a_running_thread_does_not_disturb_the_flows_already_on_it() {
    let ports = [free_port(), free_port(), free_port()];
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());

    // Two flows to start with, and room for two more to arrive later —
    // which is exactly a multiviewer opening on two tiles with a
    // four-tile layout.
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_flow_headroom(2);
    let sockets = vec![
        RxSocket::bind(&socket_config(ports[0])).expect("flow 0 binds"),
        RxSocket::bind(&socket_config(ports[1])).expect("flow 1 binds"),
    ];
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    let (mut thread, mut flows) =
        lunalux_net::spawn_rx_flows(sockets, pool, Arc::clone(&timebase), &config)
            .expect("the RX thread starts");
    let second = flows.pop().expect("flow 1");
    let first = flows.pop().expect("flow 0");

    assert_eq!(
        thread.join_headroom(),
        Some(2),
        "the thread should be able to say what room it has before anything asks for it"
    );

    let blast_a = Blast::start(ports[0]);
    let blast_b = Blast::start(ports[1]);

    let mut seen = vec![Vec::new(), Vec::new(), Vec::new()];
    pump(&[&first, &second], &mut seen, Duration::from_millis(400));

    let before = [seen[0].len(), seen[1].len()];
    assert!(
        before[0] > 0 && before[1] > 0,
        "neither flow was running before the join, so this measures nothing"
    );

    // **The patch.** A third flow joins a thread that is mid-stream.
    let joined_at = Instant::now();
    let third = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, ports[2]),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .expect("a flow joins a running thread");
    let join_took = joined_at.elapsed();
    let blast_c = Blast::start(ports[2]);

    pump(
        &[&first, &second, &third],
        &mut seen,
        Duration::from_millis(400),
    );

    let sent = [blast_a.finish(), blast_b.finish(), blast_c.finish()];
    // A last sweep, so nothing is counted as lost that was merely still
    // in the queue when the senders stopped.
    pump(
        &[&first, &second, &third],
        &mut seen,
        Duration::from_millis(200),
    );

    eprintln!(
        "  live join: flow 0 {} datagrams ({} before the join), flow 1 {} ({} before), \
         flow 2 {} after joining in {:.3} ms",
        seen[0].len(),
        before[0],
        seen[1].len(),
        before[1],
        seen[2].len(),
        join_took.as_secs_f64() * 1000.0,
    );

    // **The claim.** The neighbours are continuous across the join.
    for (index, flow) in [0usize, 1].into_iter().enumerate() {
        let holes = gaps(&seen[flow]);
        assert!(
            holes.is_empty(),
            "flow {flow} lost datagrams while another flow joined the thread: {holes:?} \
             (it received {} of {} sent)",
            seen[flow].len(),
            sent[flow]
        );
        assert!(
            seen[flow].len() > before[index],
            "flow {flow} stopped delivering after the join: {} datagrams before it and none \
             since",
            before[index]
        );
    }

    // And the joiner really joined — a test that only checked the
    // neighbours would pass if the join had quietly done nothing.
    assert!(
        !seen[2].is_empty(),
        "the flow that joined received nothing, so the join did not take effect"
    );
    assert!(
        gaps(&seen[2]).is_empty(),
        "the joined flow is itself gappy: {:?}",
        gaps(&seen[2])
    );
}

#[test]
fn a_flow_that_leaves_frees_its_slot_and_the_others_keep_running() {
    let ports = [free_port(), free_port()];
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_flow_headroom(1);
    let sockets = vec![
        RxSocket::bind(&socket_config(ports[0])).expect("flow 0 binds"),
        RxSocket::bind(&socket_config(ports[1])).expect("flow 1 binds"),
    ];
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    let (mut thread, mut flows) =
        lunalux_net::spawn_rx_flows(sockets, pool, Arc::clone(&timebase), &config)
            .expect("the RX thread starts");
    let second = flows.pop().expect("flow 1");
    let first = flows.pop().expect("flow 0");

    let blast_a = Blast::start(ports[0]);
    let mut seen = vec![Vec::new(), Vec::new()];
    pump(&[&first, &second], &mut seen, Duration::from_millis(300));
    let before = seen[0].len();
    assert!(before > 0, "flow 0 was not running");

    // Unpatch the *other* tile. Flow 0 must not notice, and the slot must
    // come back — that is what makes ten patches in a row cost nothing.
    assert_eq!(thread.join_headroom(), Some(1));
    drop(second);
    thread.leave_flow(FlowId(1)).expect("flow 1 leaves");
    assert_eq!(
        thread.join_headroom(),
        Some(2),
        "a retired slot must be offered back, or a wall routed all afternoon runs out"
    );

    // Saying it twice is not an error: a caller reconciling desired state
    // says "this tile is empty" on every pass.
    thread
        .leave_flow(FlowId(1))
        .expect("leaving twice is idempotent");
    assert_eq!(thread.join_headroom(), Some(2));

    pump(&[&first], &mut seen, Duration::from_millis(300));
    let sent = blast_a.finish();
    pump(&[&first], &mut seen, Duration::from_millis(200));

    let holes = gaps(&seen[0]);
    assert!(
        holes.is_empty(),
        "flow 0 lost datagrams while its neighbour left the thread: {holes:?} ({} of {} sent)",
        seen[0].len(),
        sent
    );
    assert!(
        seen[0].len() > before,
        "flow 0 stopped delivering after its neighbour left"
    );
}

#[test]
fn a_thread_with_no_headroom_refuses_a_join_by_name() {
    let port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    // No headroom: every caller before MV-03, unchanged.
    let config = RxConfig::new(1024).with_path(ReceivePathPreference::Socket);
    let sockets = vec![RxSocket::bind(&socket_config(port)).expect("binds")];
    let pool = BufferPool::new(256, 2048).expect("a pool");
    let (mut thread, _flows) =
        lunalux_net::spawn_rx_flows(sockets, pool, Arc::clone(&timebase), &config)
            .expect("the RX thread starts");

    assert_eq!(
        thread.join_headroom(),
        None,
        "a thread that was never asked to grow should say so rather than offering zero"
    );
    let refused = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, free_port()),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .expect_err("a thread with no headroom refuses");
    let message = refused.to_string();
    assert!(
        message.contains("flow_headroom"),
        "the refusal should name the thing to change: {message}"
    );
}

// ---------------------------------------------------------------------
// The same contract on the backend the multiviewer actually uses
// ---------------------------------------------------------------------

/// The BPF path's live join, which is the one MV-03 exists for.
///
/// The socket tests above prove the seam; this proves the thing that was
/// in doubt. On the BPF backend a join has to change the tap's **kernel
/// filter** while it is running, and doing that with `BIOCSETF` would
/// reset the descriptor and throw away whatever the other flows had
/// buffered — the same "every tile blinks" failure MV-01 documented, just
/// smaller. `BIOCSETFNR` does not, and `bpf::live_filter_swap` measures
/// that in isolation; this measures it through the whole receive path,
/// per flow, by sequence number.
///
/// Skips loudly without a BPF device, in `bpf_rx.rs`'s style: a host that
/// has not run `setup-macos-bpf-capture.sh` is not a bug in this crate,
/// but a skip that reads like a pass is how a platform assumption rots.
#[cfg(target_os = "macos")]
#[test]
fn a_bpf_tap_takes_a_new_flow_without_the_running_ones_missing_a_packet() {
    let interface = match lunalux_net::list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|iface| iface.name == "lo0")
    {
        Some(iface) => iface.name,
        None => {
            eprintln!("SKIP: no lo0 on this host");
            return;
        }
    };

    let ports = [free_port(), free_port()];
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Bpf)
        .with_flow_headroom(2);
    let named = |port: u16| RxSocketConfig {
        bind: SocketAddrV4::new(HOST, port),
        interface: InterfaceSelector::Name(interface.clone()),
        sources: Vec::new(),
        recv_buffer_bytes: 1 << 20,
        reuse_port: true,
    };

    let sockets = vec![RxSocket::bind(&named(ports[0])).expect("flow 0 binds")];
    let pool = BufferPool::new(4096, 2048).expect("a pool");
    let (mut thread, mut flows) =
        match lunalux_net::spawn_rx_flows(sockets, pool, Arc::clone(&timebase), &config) {
            Ok(started) => started,
            Err(lunalux_net::NetError::BpfUnavailable { reason }) => {
                eprintln!(
                    "SKIP: this host cannot open a BPF device ({reason}). MV-03's live join \
                     was NOT checked on the backend the multiviewer uses — run \
                     lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
                );
                return;
            }
            Err(other) => panic!("unexpected failure: {other}"),
        };
    assert_eq!(
        thread.receive_path(),
        lunalux_net::ReceivePath::Bpf,
        "asked for BPF and got something else, so this proves nothing about the tap"
    );
    let first = flows.pop().expect("flow 0");

    // The tap has to be in `poll` before anything is sent, or startup is
    // measured as loss.
    std::thread::sleep(Duration::from_millis(150));
    let blast_a = Blast::start(ports[0]);

    let mut seen = vec![Vec::new(), Vec::new()];
    pump(&[&first], &mut seen, Duration::from_millis(400));
    let before = seen[0].len();
    assert!(
        before > 0,
        "the established flow was not arriving over the tap"
    );

    // **The filter swap, through the whole path.**
    let joined_at = Instant::now();
    let second = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, ports[1]),
            interface: InterfaceSelector::Name(interface.clone()),
            sources: Vec::new(),
        })
        .expect("a flow joins a running tap");
    let join_took = joined_at.elapsed();
    let blast_b = Blast::start(ports[1]);

    pump(&[&first, &second], &mut seen, Duration::from_millis(400));
    let sent = [blast_a.finish(), blast_b.finish()];
    pump(&[&first, &second], &mut seen, Duration::from_millis(200));

    eprintln!(
        "  live join over BPF: established flow {} datagrams ({} before the join, {} sent); \
         joined flow {} of {} sent, in {:.3} ms",
        seen[0].len(),
        before,
        sent[0],
        seen[1].len(),
        sent[1],
        join_took.as_secs_f64() * 1000.0,
    );

    let holes = gaps(&seen[0]);
    assert!(
        holes.is_empty(),
        "the established flow lost datagrams when a second flow joined its tap: {holes:?}. \
         That is the failure MV-03 exists to remove — if it fires, the filter was installed \
         with something that resets the descriptor."
    );
    assert!(
        seen[0].len() > before,
        "the established flow stopped arriving after the swap"
    );
    assert!(
        !seen[1].is_empty(),
        "the joined flow received nothing, so the tap's filter never widened"
    );
}

// ---------------------------------------------------------------------
// RX-01: a thread that opens with no flows at all
// ---------------------------------------------------------------------

/// **The empty set is legal in exactly one shape**: room to grow, and an
/// interface to tap.
///
/// A thread opened this way is a wall waiting to be routed to — a
/// multiviewer with a layout and no `--sdp`, sitting in front of a
/// controller. It receives nothing until the first join, and that join is
/// the thing the whole arrangement exists for.
#[test]
fn a_thread_with_no_sockets_opens_on_an_interface_and_takes_the_first_join() {
    let port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_flow_headroom(4)
        // Named even on the socket path, where no tap is opened: the
        // configuration must mean the same thing on both backends, and a
        // caller that may land on either cannot be asked to know which.
        .with_tap_interface(Some(loopback().to_string()));
    let pool = BufferPool::new(4096, 2048).expect("a pool");

    let (mut thread, flows) =
        lunalux_net::spawn_rx_flows(Vec::new(), pool, Arc::clone(&timebase), &config)
            .expect("a thread with no flows opens");
    assert!(flows.is_empty(), "nothing is being received yet");
    assert_eq!(
        thread.join_headroom(),
        Some(4),
        "every slot is still free on a thread that started empty"
    );

    let blast = Blast::start(port);
    let joined = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, port),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .expect("the first flow joins a thread that started with none");
    assert_eq!(
        joined.flow(),
        FlowId(0),
        "the first join takes the first slot"
    );

    // And it really receives: a thread that opened deaf and stayed deaf
    // would pass every assertion above.
    let mut seen = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    while seen.is_empty() && Instant::now() < until {
        drain(&joined, &mut seen);
        std::thread::sleep(Duration::from_millis(5));
    }
    blast.finish();
    assert!(
        !seen.is_empty(),
        "the flow joined a thread that started empty but no packet arrived"
    );

    thread.shutdown();
}

/// **The new case must not become a silent guess.** An empty set with
/// headroom and no interface is refused, naming the field to set.
///
/// Falling back would be worse than refusing: with nothing to tap, the
/// thread would open on the socket path, and a nine-tile wall would then
/// run at the receive performance M4-08 measured at 37.6% loss with
/// nobody told why.
#[test]
fn an_empty_set_without_an_interface_is_refused_by_name() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(1024).with_flow_headroom(4);
    let pool = BufferPool::new(256, 2048).expect("a pool");

    let refused = lunalux_net::spawn_rx_flows(Vec::new(), pool, Arc::clone(&timebase), &config)
        .err()
        .expect("an empty set with no interface is refused");
    let message = refused.to_string();
    assert!(
        message.contains("tap_interface"),
        "the refusal must name the field to set: {message}"
    );
}

/// And an empty set with **no headroom** is still the old refusal: a
/// thread with no flows and no way to gain any would receive nothing,
/// ever. Two different mistakes, two different sentences.
#[test]
fn an_empty_set_without_headroom_is_still_refused() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(1024).with_tap_interface(Some(loopback().to_string()));
    let pool = BufferPool::new(256, 2048).expect("a pool");

    let refused = lunalux_net::spawn_rx_flows(Vec::new(), pool, Arc::clone(&timebase), &config)
        .err()
        .expect("an empty set with no headroom is refused");
    let message = refused.to_string();
    assert!(
        message.contains("flow_headroom"),
        "the refusal must name what would make it openable: {message}"
    );
}

/// **A wall survives being emptied.** Taking the last tile off a growable
/// thread leaves it idle, not finished — the next thing an operator does
/// is route something in again.
///
/// This is the same defect RX-01 fixes at the other end, reached from the
/// other direction: an all-disconnected sink used to end the RX thread,
/// so a wall emptied once refused every patch afterwards with "the RX
/// thread has stopped".
#[test]
fn a_growable_thread_survives_every_flow_leaving() {
    let first = free_port();
    let second = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Socket)
        .with_flow_headroom(4)
        .with_tap_interface(Some(loopback().to_string()));
    let pool = BufferPool::new(4096, 2048).expect("a pool");

    let (mut thread, _none) =
        lunalux_net::spawn_rx_flows(Vec::new(), pool, Arc::clone(&timebase), &config)
            .expect("a thread with no flows opens");

    let joined = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, first),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .expect("the first flow joins");
    let slot = joined.flow();
    // Dropping the handle is what disconnects the lane — the wall taking
    // its last tile off.
    drop(joined);
    thread.leave_flow(slot).expect("the flow leaves");

    let blast = Blast::start(second);
    let again = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, second),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .expect("a wall emptied back to nothing can still be routed to");

    let mut seen = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    while seen.is_empty() && Instant::now() < until {
        drain(&again, &mut seen);
        std::thread::sleep(Duration::from_millis(5));
    }
    blast.finish();
    assert!(
        !seen.is_empty(),
        "the wall was routed to again but nothing arrived"
    );

    thread.shutdown();
}

/// The loopback interface's kernel name, which differs by platform.
fn loopback() -> &'static str {
    if cfg!(target_os = "macos") {
        "lo0"
    } else {
        "lo"
    }
}

/// **The flow-less tap, on the backend it exists for.**
///
/// The socket-path tests above prove the seam; this proves the thing that
/// was in doubt. A BPF tap is opened on an interface with **no flows at
/// all** — a filter that rejects everything — and the first join widens
/// it. Before RX-01 this could not be expressed twice over: `BpfTap::open`
/// refused an empty flow list, and the filter builder would have emitted
/// an "empty" program that *accepted every IPv4/UDP frame on the
/// interface*, which is why refusing was the right thing to do until the
/// builder could say the other thing.
///
/// Skips loudly without a BPF device, in this file's style: a host that
/// has not run `setup-macos-bpf-capture.sh` is not a bug in this crate,
/// but a skip that reads like a pass is how a platform assumption rots.
#[cfg(target_os = "macos")]
#[test]
fn a_flow_less_bpf_tap_opens_and_the_first_join_widens_its_filter() {
    let interface = match lunalux_net::list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|iface| iface.name == "lo0")
    {
        Some(iface) => iface.name,
        None => {
            eprintln!("SKIP: no lo0 on this host");
            return;
        }
    };

    let port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(4096)
        .with_path(ReceivePathPreference::Bpf)
        .with_flow_headroom(4)
        .with_tap_interface(Some(interface.clone()));
    let pool = BufferPool::new(4096, 2048).expect("a pool");

    let (mut thread, flows) =
        match lunalux_net::spawn_rx_flows(Vec::new(), pool, Arc::clone(&timebase), &config) {
            Ok(started) => started,
            Err(lunalux_net::NetError::BpfUnavailable { reason }) => {
                eprintln!(
                    "SKIP: this host cannot open a BPF device ({reason}). RX-01's flow-less \
                     tap was NOT checked on the backend a wall uses — run \
                     lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
                );
                return;
            }
            Err(other) => panic!("unexpected failure: {other}"),
        };
    assert!(flows.is_empty(), "a tap with no flows receives nothing yet");
    assert_eq!(
        thread.receive_path(),
        lunalux_net::ReceivePath::Bpf,
        "asked for BPF and got something else, so this proves nothing about the tap"
    );

    // The tap has to be in `poll` before anything is sent, or startup is
    // measured as loss.
    std::thread::sleep(Duration::from_millis(150));
    let joined = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(HOST, port),
            interface: InterfaceSelector::Name(interface.clone()),
            sources: Vec::new(),
        })
        .expect("the first flow joins a tap that was opened with none");
    let blast = Blast::start(port);

    let mut seen = Vec::new();
    let until = Instant::now() + Duration::from_secs(3);
    while seen.is_empty() && Instant::now() < until {
        drain(&joined, &mut seen);
        std::thread::sleep(Duration::from_millis(5));
    }
    blast.finish();
    assert!(
        !seen.is_empty(),
        "the filter was widened for this flow but the tap delivered nothing — a flow-less \
         tap that cannot be widened is worse than one that was never opened"
    );

    thread.shutdown();
}
