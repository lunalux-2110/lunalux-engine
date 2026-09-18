//! **A stream that would not fit the thread's buffers is refused by name,
//! on both paths.**
//!
//! A growable RX thread's packet pool is sized when the group is opened
//! and cannot grow under it: the buffers are reserved up front precisely
//! so that a patch is an index assignment rather than an allocation
//! (MV-03). So a stream whose datagrams are larger than that pool's
//! buffers cannot be joined onto it — every datagram would be **truncated
//! at the buffer's length**, which reaches a consumer as a damaged
//! picture with nothing anywhere saying the buffer size was the reason.
//!
//! A jumbo stream is exactly this case and not a hypothetical one: an SDP
//! declaring `MAXUDP=8012` sizes its receiver's buffers at 8012 bytes
//! (frame-model.md), and a wall opened on ordinary-MTU tiles has a
//! 1500-byte pool. Routing that stream to that wall is one controller
//! click.
//!
//! MV-05 added the guard on the compressed join and deliberately left the
//! raw twin alone — "one guard is a fix while two is straying" — which
//! C-07 is the brief for. Neither had a test; this is both.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;

use lunalux_codec_host::CodecRegistry;
use lunalux_stream::{CodedReceiverConfig, Engine, ReceiverConfig, StreamError};
use lunalux_timebase::{SystemTimeBase, TimeBase};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn free_port() -> u16 {
    let probe = UdpSocket::bind(SocketAddrV4::new(HOST, 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    port
}

/// A receivable uncompressed description on a loopback port, with
/// `MAXUDP` if one is wanted.
fn raw_sdp(port: u16, max_udp: Option<u32>) -> String {
    let jumbo = match max_udp {
        Some(bytes) => format!(" MAXUDP={bytes};"),
        None => String::new(),
    };
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=pool guard\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 96\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=128; height=64; \
         exactframerate=30;{jumbo}\r\n"
    )
}

fn raw_config(port: u16, max_udp: Option<u32>) -> ReceiverConfig {
    let text = raw_sdp(port, max_udp);
    let parsed = lunalux_sdp::parse(&text).expect("the description parses");
    ReceiverConfig::from_stream_description(&parsed.description).expect("and is receivable")
}

/// The same description as a **compressed** one, so the two halves of this
/// file differ in the path taken and nothing else.
fn coded_config(port: u16, buffer_bytes: usize) -> CodedReceiverConfig {
    let text = raw_sdp(port, None).replace("raw/90000", "lunalux-null/90000");
    let parsed = lunalux_sdp::parse(&text).expect("the description parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    config.packet_buffer_bytes = buffer_bytes;
    config
}

#[test]
fn a_raw_join_wanting_bigger_buffers_than_the_group_has_is_refused_by_name() {
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    // A wall opened on an ordinary-MTU tile: the pool's buffers are 1500
    // bytes, because that is what the tile that opened it asked for.
    let (group, _receivers) = engine
        .add_receivers_growable(vec![raw_config(free_port(), None)], 2, None)
        .expect("a growable group opens");
    assert_eq!(
        group.buffer_bytes(),
        1500,
        "the pool the tiles were sized by"
    );

    // And a jumbo stream routed to it afterwards.
    let jumbo = raw_config(free_port(), Some(8012));
    assert_eq!(
        jumbo.packet_buffer_bytes, 8012,
        "the description's MAXUDP is what sizes it"
    );
    let refused = engine
        .join_receiver(&group, jumbo)
        .expect_err("a stream that cannot fit the pool must be refused");

    match refused {
        StreamError::PacketBufferTooSmallForGroup { wanted, available } => {
            assert_eq!(wanted, 8012);
            assert_eq!(available, 1500);
        }
        other => panic!("refused for the wrong reason: {other}"),
    }
    // The message is the point: an operator has to be able to tell this
    // apart from a broken stream.
    let said = refused.to_string();
    assert!(said.contains("8012"), "{said}");
    assert!(said.contains("1500"), "{said}");

    // And the guard refuses rather than half-joining: a stream that fits
    // still lands on the same group afterwards.
    engine
        .join_receiver(&group, raw_config(free_port(), None))
        .expect("an ordinary stream still joins the group the refusal left intact");
    engine.shutdown();
}

#[test]
fn a_coded_join_wanting_bigger_buffers_than_the_group_has_is_refused_the_same_way() {
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let (group, _receivers) = engine
        .add_receivers_growable(vec![raw_config(free_port(), None)], 2, None)
        .expect("a growable group opens");

    let refused = engine
        .join_coded_receiver(&group, coded_config(free_port(), 8012), &plugin)
        .expect_err("a compressed stream that cannot fit the pool must be refused");
    match refused {
        StreamError::PacketBufferTooSmallForGroup { wanted, available } => {
            assert_eq!(wanted, 8012);
            assert_eq!(available, 1500);
        }
        other => panic!("refused for the wrong reason: {other}"),
    }

    engine
        .join_coded_receiver(&group, coded_config(free_port(), 1500), &plugin)
        .expect("a compressed stream that fits still joins");
    engine.shutdown();
}
