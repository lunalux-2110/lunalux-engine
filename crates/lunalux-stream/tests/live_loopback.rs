//! The live path, on a real socket: `Engine::add_receiver` binds, receives,
//! reassembles and delivers.
//!
//! The replay tests drive a session through a substituted packet source, which
//! is what makes them exact — but it means nothing in them exercises
//! `RxSocket::bind`, the RX thread, or the packet pool underneath a session.
//! This test does, over unicast loopback (so it needs no multicast-capable
//! interface and no privileges, and runs the same on macOS and Linux), with a
//! synthetic 64x4 stream this file packetizes itself.
//!
//! Deliberately tolerant about *how many* frames arrive: the kernel is
//! entitled to drop a loopback datagram. It is not tolerant about what a
//! delivered frame contains — every complete frame must be byte-exact.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::{Engine, ReceiverConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 4;
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x1234_5678;
const FRAMES: u32 = 5;
const FIRST_TIMESTAMP: u32 = 90_000;
const TICKS_PER_FRAME: u32 = 1500;

/// Budget chosen so each payload carries exactly one scan row: 2 bytes of
/// extended sequence number + a 6-byte SRD header + 160 bytes of row, with too
/// little left for another header plus a pixel group.
const PAYLOAD_BUDGET: usize = 175;

/// A distinctive frame: every byte derived from the frame number, so a
/// received frame proves which frame it is and that every row landed where it
/// belonged.
fn frame_bytes(frame: u32) -> Vec<u8> {
    let len = scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry");
    (0..len)
        .map(|i| (i as u32).wrapping_mul(7).wrapping_add(frame * 31) as u8)
        .collect()
}

fn sdp(port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=loopback\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP {PAYLOAD_TYPE}\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
         height={HEIGHT}; exactframerate=60\r\n"
    )
}

/// A port nothing else is using: bind an ephemeral socket, note its port, let
/// it go. A race in principle, unnoticeable in practice, and the alternative
/// (a hard-coded port) collides with other test runs for real.
fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind probe socket")
        .local_addr()
        .expect("probe socket has an address")
        .port()
}

#[test]
fn a_session_on_a_real_socket_receives_real_frames() {
    let port = free_port();
    let parsed = lunalux_sdp::parse(&sdp(port)).expect("generated SDP parses");
    let config = ReceiverConfig::from_stream_description(&parsed.description)
        .expect("a unicast 64x4 stream is receivable")
        .with_frame_buffers(4, 3)
        .with_packet_buffers(256, 1500, 512);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine
        .add_receiver(config)
        .expect("socket binds and session starts");

    // Send from another thread, at a frame period apart, while this one
    // consumes: a receiver and its consumer running at the same time is the
    // situation being tested, and it keeps the delivery queue from filling.
    let sender_thread = std::thread::spawn(move || send_frames(port));

    // Collect whatever arrives within a generous window.
    let mut complete = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && complete < FRAMES as usize {
        let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
        if !frame.is_complete() {
            // A dropped loopback datagram is the kernel's right; a *wrong*
            // frame is not, so damaged frames are counted and skipped.
            continue;
        }
        let number = (frame.rtp_time - FIRST_TIMESTAMP) / TICKS_PER_FRAME;
        assert_eq!(
            &frame.data[..],
            frame_bytes(number).as_slice(),
            "frame {number} came back with different pixels than were sent"
        );
        complete += 1;
    }

    sender_thread.join().expect("the sender thread finished");
    let stats = engine
        .stop_session(receiver.id())
        .expect("session was running");
    assert!(
        complete >= 1,
        "no complete frame survived the loopback: {stats:#?}"
    );
    assert_eq!(stats.parse_errors_rtp, 0, "{stats:#?}");
    assert_eq!(stats.parse_errors_srd, 0, "{stats:#?}");
    assert_eq!(stats.placement_errors, 0, "{stats:#?}");
    assert_eq!(stats.packets_wrong_payload_type, 0, "{stats:#?}");
    assert_eq!(
        stats.rx.drops(),
        0,
        "the packet pool and queue were sized for this: {stats:#?}"
    );
    assert!(stats.rx.packets > 0, "{stats:#?}");
}

/// The session thread asks for the reservation M2-10 sized for it, and
/// reports back what the kernel actually granted.
///
/// Asserting the numbers matters as much as asserting that *some*
/// reservation exists: ADR 0009 measured the kernel silently raising
/// `computation` to `constraint / 2`, so a session could be running under a
/// reservation twice the size of the one in the source and nothing would
/// say so. What this checks is that the readback is a readback.
#[cfg(target_os = "macos")]
#[test]
fn a_session_thread_runs_under_the_reservation_it_declares() {
    let port = free_port();
    let parsed = lunalux_sdp::parse(&sdp(port)).expect("SDP parses");
    let config = ReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine.add_receiver(config).expect("bind and start");

    let policy = receiver
        .thread_policy()
        .expect("macOS grants an unprivileged time-constraint reservation");
    assert_eq!(policy.period_ns, 500_000, "{policy:?}");
    assert_eq!(policy.computation_ns, 100_000, "{policy:?}");
    assert_eq!(
        policy.constraint_ns,
        2 * policy.computation_ns,
        "ADR 0009's sizing rule is not what is in force: {policy:?}"
    );
    engine.shutdown();
}

#[test]
fn a_stream_description_that_cannot_be_received_never_opens_a_socket() {
    let port = free_port();
    let text = sdp(port).replace("sampling=YCbCr-4:2:2", "sampling=RGB");
    let parsed = lunalux_sdp::parse(&text).expect("SDP parses");
    let err = ReceiverConfig::from_stream_description(&parsed.description)
        .expect_err("RGB is not receivable");
    assert!(err.to_string().contains("sampling=RGB"), "{err}");

    // And the port is still free, because nothing bound it.
    assert!(UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_ok());
}

/// Packetize and send [`FRAMES`] synthetic frames to `port`, a frame period
/// apart, exactly as a 2110 sender would lay them out: one scan row per
/// packet, marker bit on each frame's last packet.
fn send_frames(port: u16) {
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut sequence: u32 = 0;
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];
    for frame in 0..FRAMES {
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
                timestamp: FIRST_TIMESTAMP + frame * TICKS_PER_FRAME,
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let len =
                st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                    .expect("RTP packet fits");
            sender.send_to(&packet[..len], target).expect("send");
            sequence = sequence.wrapping_add(1);
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}
