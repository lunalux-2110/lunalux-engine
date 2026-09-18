//! **A compressed tile answers about its cable, exactly as a raw one
//! does.**
//!
//! V-03 gave a session an interface watch so a window can say "the cable
//! went" rather than showing black and letting an operator guess. The
//! `RxFlow` a compressed join returns has carried that watch since MV-03,
//! exactly as a raw join's does — `join_coded_receiver` simply dropped it,
//! and MV-02 flagged the accessor as "the -22 session's to grow".
//!
//! It matters on a **mixed** wall in a way it never did on a standalone
//! compressed viewer: one tile saying "cable gone" while its neighbour on
//! the same cable says nothing reads as a bug in the tool rather than as
//! news about the cable. So the assertion worth making is not that a
//! compressed session has a link, but that the two kinds **agree** — same
//! thread, same interface, same answer.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;

use lunalux_codec_host::CodecRegistry;
use lunalux_net::InterfaceSelector;
use lunalux_stream::{CodedReceiverConfig, Engine, ReceiverConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn free_port() -> u16 {
    let probe = UdpSocket::bind(SocketAddrV4::new(HOST, 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    port
}

/// The loopback interface's kernel name, or a skip if this host has none
/// to name.
fn loopback() -> Option<String> {
    let want = if cfg!(target_os = "macos") {
        "lo0"
    } else {
        "lo"
    };
    lunalux_net::list_interfaces()
        .ok()?
        .into_iter()
        .find(|iface| iface.name == want)
        .map(|iface| iface.name)
}

fn sdp(port: u16, encoding: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=link\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 96\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:96 {encoding}/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=128; height=64; \
         exactframerate=30\r\n"
    )
}

fn raw_config(port: u16, iface: &str) -> ReceiverConfig {
    let parsed = lunalux_sdp::parse(&sdp(port, "raw")).expect("parses");
    ReceiverConfig::from_stream_description(&parsed.description)
        .expect("receivable")
        .with_interface(InterfaceSelector::Name(iface.to_string()))
}

fn coded_config(port: u16, iface: &str) -> CodedReceiverConfig {
    let parsed = lunalux_sdp::parse(&sdp(port, "lunalux-null")).expect("parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    config.interface = InterfaceSelector::Name(iface.to_string());
    config
}

#[test]
fn a_compressed_tile_and_a_raw_one_on_the_same_cable_say_the_same_thing() {
    let Some(iface) = loopback() else {
        eprintln!("SKIP: this host has no loopback interface to name");
        return;
    };
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    // A wall: one raw tile at startup, room for more to be routed in.
    let (group, mut raw) = engine
        .add_receivers_growable(vec![raw_config(free_port(), &iface)], 4, None)
        .expect("a growable group opens");
    let raw = raw.pop().expect("the raw tile");

    // And a compressed tile patched onto the same thread.
    let coded = engine
        .join_coded_receiver(&group, coded_config(free_port(), &iface), &plugin)
        .expect("a compressed tile joins the wall");

    let raw_link = raw.link();
    let coded_link = coded.link();
    assert!(
        raw_link.is_some(),
        "a raw tile on a named interface has always reported its link"
    );
    assert!(
        coded_link.is_some(),
        "and a compressed tile on the same interface must too — before C-07 this was None, \
         so a mixed wall could have one tile reporting a cable fault and its neighbour on the \
         same cable saying nothing"
    );

    // Same cable, same story: on a healthy interface neither has anything
    // to report, and whatever they say they say together.
    let raw_link = raw_link.expect("checked above");
    let coded_link = coded_link.expect("checked above");
    assert_eq!(
        raw_link.note().is_some(),
        coded_link.note().is_some(),
        "two tiles on one interface disagreed about it: raw {:?}, coded {:?}",
        raw_link.note(),
        coded_link.note()
    );

    engine.shutdown();
}

/// And a compressed session on its **own** socket reports `None`, the same
/// as a raw one does: there is no shared thread to have taken a link off,
/// and inventing one would be worse than saying nothing.
#[test]
fn a_compressed_session_on_its_own_socket_has_no_link_to_report() {
    let Some(iface) = loopback() else {
        eprintln!("SKIP: this host has no loopback interface to name");
        return;
    };
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine
        .add_coded_receiver(coded_config(free_port(), &iface), &plugin)
        .expect("a standalone compressed session starts");
    assert!(receiver.link().is_none());
    engine.shutdown();
}
