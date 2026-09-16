//! One source, many destinations: N sessions on a single arriving flow.
//!
//! The owner's V-05 report: patching one source to two viewer windows left
//! the second saying "no signal" while the first played. Two windows on one
//! machine are two receiver sessions consuming the same `(group, port)` in
//! one process, and that is what this file exercises — the multiviewer's
//! core operation, and the reason ST 2110 uses multicast at all.
//!
//! ```text
//!   packetize once ─▶ sender ─▶ 239.77.<pid>.1:5004 ─▶ lo0 ─┬─▶ session A
//!                                                           ├─▶ session B
//!                                                           └─▶ session C
//! ```
//!
//! **Multicast on the loopback interface, not unicast**, for the same
//! reason `multistream_receive.rs` says: on Darwin that is the BPF path,
//! which is what the bench and the viewer actually run, and the BPF path
//! is where the demux lives. A unicast reproduction would exercise a
//! receive path the owner never hit. The unicast case is covered too —
//! it is the socket path, where the dispatch differs — but separately and
//! explicitly.
//!
//! Deliberately tolerant about *how many* frames arrive: the kernel is
//! entitled to drop a loopback datagram. It is not tolerant about a
//! session receiving *nothing*, which is the bug, nor about a delivered
//! frame's contents.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_net::{list_interfaces, InterfaceSelector};
use lunalux_stream::{Engine, Receiver, ReceiverConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 4;
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x1234_5678;
const FIRST_TIMESTAMP: u32 = 90_000;
const TICKS_PER_FRAME: u32 = 1500;

/// Budget chosen so each payload carries exactly one scan row — the same
/// arithmetic `live_loopback.rs` uses, for the same reason: a frame that
/// comes back byte-exact proves every row landed where it belonged.
const PAYLOAD_BUDGET: usize = 175;

/// A frame period for the sender. Fast enough that a test collects several
/// frames in a second, slow enough that loopback never has to drop one.
const FRAME_PERIOD: Duration = Duration::from_millis(16);

/// How long a test waits for a session to produce the frames it wants.
/// Generous: the point is never "how fast", only "at all".
const PATIENCE: Duration = Duration::from_secs(5);

/// A distinctive frame: every byte derived from the frame number, so a
/// received frame proves which frame it is.
fn frame_bytes(frame: u32) -> Vec<u8> {
    let len = scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry");
    (0..len)
        .map(|i| (i as u32).wrapping_mul(7).wrapping_add(frame * 31) as u8)
        .collect()
}

/// The interface a BPF tap has to be named, and the one the sender pins to.
/// `lo0` on Darwin, `lo` on Linux (R-10): looked up, never assumed.
fn loopback_interface_name() -> String {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface")
        .name
}

/// A group nothing else on this machine is using. The third octet is this
/// process's id, not a constant: two test binaries on fixed groups join and
/// send into each other's streams, which looks exactly like the bug being
/// tested (`multistream_receive.rs` learned this the expensive way).
fn group() -> Ipv4Addr {
    let pid = std::process::id();
    Ipv4Addr::new(239, 77, (pid % 251) as u8 + 1, 1)
}

fn sdp(dest: SocketAddrV4) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=fanout\r\n\
         t=0 0\r\n\
         m=video {} RTP/AVP {PAYLOAD_TYPE}\r\n\
         c=IN IP4 {}/32\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
         height={HEIGHT}; exactframerate=60\r\n",
        dest.port(),
        dest.ip(),
    )
}

/// The receiver config every session in a fan-out test is built from — the
/// *same* description, which is the whole point: one source, many
/// destinations means N sessions holding N copies of one config.
fn config_for(dest: SocketAddrV4, interface: Option<&str>) -> ReceiverConfig {
    let parsed = lunalux_sdp::parse(&sdp(dest)).expect("generated SDP parses");
    let mut config = ReceiverConfig::from_stream_description(&parsed.description)
        .expect("a 64x4 stream is receivable")
        .with_frame_buffers(4, 3)
        .with_packet_buffers(256, 1500, 512);
    if let Some(name) = interface {
        config = config.with_interface(InterfaceSelector::Name(name.to_string()));
    }
    config
}

/// A port nothing else is using.
fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind probe socket")
        .local_addr()
        .expect("probe socket has an address")
        .port()
}

/// A sender that keeps emitting frames until it is dropped.
struct Sender {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sender {
    /// Start sending to `dest`, leaving from `interface`'s address so a
    /// multicast datagram goes where the receivers are looking.
    fn start(dest: SocketAddrV4, interface: Ipv4Addr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || send_frames(dest, interface, &stop))
        };
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A socket that can reach `dest`: for a group, pinned to `interface` with
/// loopback delivery on, because without `IP_MULTICAST_LOOP` a group sent
/// from this host is never seen by this host.
fn open_sender(dest: SocketAddrV4, interface: Ipv4Addr) -> UdpSocket {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("socket");
    if dest.ip().is_multicast() {
        socket
            .set_multicast_if_v4(&interface)
            .expect("IP_MULTICAST_IF");
        socket
            .set_multicast_loop_v4(true)
            .expect("IP_MULTICAST_LOOP");
    }
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
        .expect("bind sender");
    UdpSocket::from(socket)
}

/// Packetize and send synthetic frames to `dest` a frame period apart,
/// exactly as a 2110 sender would lay them out: one scan row per packet,
/// marker bit on each frame's last packet.
fn send_frames(dest: SocketAddrV4, interface: Ipv4Addr, stop: &AtomicBool) {
    let sender = open_sender(dest, interface);
    let mut sequence: u32 = 0;
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];
    let mut frame: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let bytes = frame_bytes(frame);
        let mut packetizer =
            Packetizer::new(WIDTH, HEIGHT, false, &bytes, PAYLOAD_BUDGET).expect("packetizer");
        while let Some(built) = packetizer
            .next_into(sequence, &mut payload)
            .expect("payload fits its budget")
        {
            let header = RtpHeader {
                marker: built.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: sequence as u16,
                timestamp: FIRST_TIMESTAMP.wrapping_add(frame.wrapping_mul(TICKS_PER_FRAME)),
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let len =
                st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                    .expect("RTP packet fits");
            let _ = sender.send_to(&packet[..len], dest);
            sequence = sequence.wrapping_add(1);
        }
        frame = frame.wrapping_add(1);
        thread::sleep(FRAME_PERIOD);
    }
}

/// Wait for `wanted` complete, byte-exact frames on `receiver`, or say what
/// arrived instead.
fn collect_frames(receiver: &Receiver, wanted: usize, patience: Duration) -> usize {
    let deadline = Instant::now() + patience;
    let mut complete = 0usize;
    while Instant::now() < deadline && complete < wanted {
        let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
        if !frame.is_complete() {
            // A dropped loopback datagram is the kernel's right; a *wrong*
            // frame is not.
            continue;
        }
        let number = frame.rtp_time.wrapping_sub(FIRST_TIMESTAMP) / TICKS_PER_FRAME;
        assert_eq!(
            &frame.data[..],
            frame_bytes(number).as_slice(),
            "frame {number} came back with different pixels than were sent"
        );
        complete += 1;
    }
    complete
}

/// The address of the loopback interface, which a multicast sender has to
/// leave from for this host to see its own group.
fn loopback_address(name: &str) -> Ipv4Addr {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.name == name)
        .and_then(|i| i.ipv4.first().copied())
        .expect("the loopback interface has an address")
}

/// V-05's reproduction, and the acceptance criterion behind it: one source
/// patched to two destinations must feed **both**.
#[test]
fn one_multicast_source_feeds_two_sessions() {
    let interface = loopback_interface_name();
    let dest = SocketAddrV4::new(group(), free_port());
    let config = config_for(dest, Some(&interface));

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receivers = engine
        .add_receivers(vec![
            config.clone().with_name("A"),
            config.clone().with_name("B"),
        ])
        .expect("two sessions on one group start");

    let _sender = Sender::start(dest, loopback_address(&interface));

    for receiver in &receivers {
        let complete = collect_frames(receiver, 2, PATIENCE);
        assert!(
            complete >= 2,
            "session {:?} saw {complete} complete frames — the other consumer took its \
             packets: {:#?}",
            receiver.name(),
            receiver.stats()
        );
    }
}

/// The multiviewer shape, proven early: three windows on one camera.
#[test]
fn one_multicast_source_feeds_three_sessions() {
    let interface = loopback_interface_name();
    let dest = SocketAddrV4::new(group(), free_port());
    let config = config_for(dest, Some(&interface));

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receivers = engine
        .add_receivers(vec![
            config.clone().with_name("top-left"),
            config.clone().with_name("top-right"),
            config.clone().with_name("bottom-left"),
        ])
        .expect("three sessions on one group start");

    let _sender = Sender::start(dest, loopback_address(&interface));

    for receiver in &receivers {
        let complete = collect_frames(receiver, 2, PATIENCE);
        assert!(
            complete >= 2,
            "slot {:?} saw {complete} complete frames: {:#?}",
            receiver.name(),
            receiver.stats()
        );
    }
}

/// Unpatching one window must leave the other playing: the flow leaves the
/// tap only when its *last* consumer goes.
#[test]
fn stopping_one_consumer_leaves_the_other_receiving() {
    let interface = loopback_interface_name();
    let dest = SocketAddrV4::new(group(), free_port());
    let config = config_for(dest, Some(&interface));

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let mut receivers = engine
        .add_receivers(vec![
            config.clone().with_name("kept"),
            config.clone().with_name("unpatched"),
        ])
        .expect("two sessions on one group start");

    let _sender = Sender::start(dest, loopback_address(&interface));

    let going = receivers.pop().expect("two receivers");
    let kept = receivers.pop().expect("two receivers");
    assert!(
        collect_frames(&kept, 1, PATIENCE) >= 1,
        "{:#?}",
        kept.stats()
    );

    let before = kept.stats().frames_completed;
    engine
        .stop_session(going.id())
        .expect("session was running");
    drop(going);

    assert!(
        collect_frames(&kept, 2, PATIENCE) >= 2,
        "the surviving window stopped when its neighbour was unpatched: {:#?}",
        kept.stats()
    );
    assert!(
        kept.stats().frames_completed > before,
        "no frame arrived after the neighbour left: {:#?}",
        kept.stats()
    );
}

/// The socket path's half of the same contract. Unicast never reaches a BPF
/// tap on Darwin (`retain_sockets` keeps those sockets bound and delivering),
/// so this is the other dispatch the brief asks for — and the one the
/// viewer's own synthetic mode runs on.
#[test]
fn one_unicast_source_feeds_two_sessions() {
    let dest = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let config = config_for(dest, None);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receivers = engine
        .add_receivers(vec![
            config.clone().with_name("A"),
            config.clone().with_name("B"),
        ])
        .expect("two sessions on one unicast port start");

    let _sender = Sender::start(dest, Ipv4Addr::LOCALHOST);

    for receiver in &receivers {
        let complete = collect_frames(receiver, 2, PATIENCE);
        assert!(
            complete >= 2,
            "session {:?} saw {complete} complete frames: {:#?}",
            receiver.name(),
            receiver.stats()
        );
    }
}
