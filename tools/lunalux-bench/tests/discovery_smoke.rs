//! Two LunaLux nodes on one machine, found and read with nothing
//! configured.
//!
//! This is M6-03's acceptance criteria run end to end, in one process,
//! with no hardware: two nodes are hosted and advertised, the directory
//! browses the network and finds them without an address anywhere, picks
//! the API version out of each advertisement, and reads what each one has
//! with the same client that drives the bench converter. Then one is
//! withdrawn — a device being unplugged, from every watcher's point of
//! view — and the list loses it.
//!
//! The one thing it cannot do offline is the converter's own nine senders
//! and nine receivers. That is a bench-day check (M6-03 SESSION-NOTES);
//! the *mechanism* it would exercise is the one measured here.
//!
//! Everything mDNS here happens **local-only** (R-30) where the machine's
//! daemon has a local-only mode: the two nodes are registered and browsed
//! on [`dnssd::InterfaceIndex::LOCAL_ONLY`], so a `cargo test` does not
//! put two imaginary LunaLux machines onto whatever network the developer
//! is on. It is also what a machine set up for loopback does in earnest —
//! `crate::node::nmos_link` resolves a loopback NMOS link to exactly this
//! index — so the path under test is the shipped one rather than a
//! test-only shortcut.
//!
//! **Avahi has no local-only mode** (LX-04), so on a Linux box this runs
//! on one real interface instead, the same way `lunalux-nmos`'s own
//! daemon tests already do there. Skipping would have been the other
//! option and is the worse one: this is the test that covers the bench's
//! whole discovery path — advertise, browse, resolve, peek, withdraw —
//! and the Linux gate is the only thing standing behind "portable" now
//! that CI is retired. The node names carry this process's pid, so what
//! it puts on the wire for a few seconds is unmistakably a test run's.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_bench::advertise::Advertisement;
use lunalux_bench::discovery::{NodeDirectory, NodeSummary};
use lunalux_bench::node;
use lunalux_config::Config;
use lunalux_nmos::dnssd::{self, InterfaceIndex};
use lunalux_nmos_node::{Node, SenderRegistration};

/// Ports well away from anything this project serves by default, so a
/// LunaLux Bench already running on this machine cannot be mistaken for
/// one of these.
const FIRST_PORT: u16 = 17811;
const SECOND_PORT: u16 = 17812;

const PATIENCE: Duration = Duration::from_secs(20);

const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=LunaLux test sender\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.1/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

/// The interface these two nodes advertise and browse on: local-only
/// where the daemon implements it, and otherwise the first interface
/// `lunalux_config::discover_interface` would itself choose — up,
/// running, multicast-capable, addressed and not loopback.
///
/// `None` on a machine that has neither, which is a skip rather than a
/// failure: there is nothing to pin DNS-SD to and ADR 0020 forbids the
/// "every interface" index that would paper over it.
fn browse_on() -> Option<InterfaceIndex> {
    if dnssd::LOCAL_ONLY_SUPPORTED {
        return Some(InterfaceIndex::LOCAL_ONLY);
    }
    lunalux_net::list_interfaces()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            i.is_usable_for_multicast() && !i.flags.is_loopback && i.primary_ipv4().is_some()
        })
        .find_map(|i| InterfaceIndex::new(i.index))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-discovery-smoke-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    dir.join("config.toml")
}

/// Hosts a node on `port` and serves it, the way `main` does.
fn host(name: &str, port: u16) -> Option<Arc<Node>> {
    let node = node::build(&Config::default(), &scratch(name), port);
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    match node::serve(Arc::clone(&node), addr, node::ignore_changes()) {
        Ok(()) => Some(node),
        Err(message) => {
            eprintln!("skipped: cannot serve a node on {addr} ({message})");
            None
        }
    }
}

fn wait_for(
    directory: &NodeDirectory,
    what: &str,
    want: impl Fn(&[NodeSummary]) -> bool,
) -> Vec<NodeSummary> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let listed = directory.directory();
        if want(&listed.nodes) {
            return listed.nodes;
        }
        if Instant::now() >= deadline {
            panic!(
                "waited {PATIENCE:?} for {what}; the directory shows {:#?}{}",
                listed.nodes,
                listed
                    .message
                    .map(|message| format!(" (message: {message})"))
                    .unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn find<'a>(nodes: &'a [NodeSummary], name: &str) -> &'a NodeSummary {
    nodes
        .iter()
        .find(|node| node.name == name)
        .unwrap_or_else(|| panic!("no node called {name} in {nodes:#?}"))
}

#[test]
fn a_second_lunalux_node_shows_up_beside_the_first_with_nothing_configured() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }

    let Some(here) = browse_on() else {
        eprintln!("skipped: this machine has no interface to pin DNS-SD to");
        return;
    };
    eprintln!("advertising and browsing on {here}");

    let run = std::process::id();
    let first_name = format!("LunaLux test A {run}");
    let second_name = format!("LunaLux test B {run}");

    let Some(first_node) = host("first", FIRST_PORT) else {
        return;
    };
    // One sender on it, so the peek has something to count — this is what
    // a Demo or a measurement registers while it is on the wire.
    first_node
        .register_sender(&SenderRegistration {
            key: "smoke".into(),
            label: "Test pattern".into(),
            description: "1920x1080@60".into(),
            sdp: SDP.to_string(),
            interface_bindings: first_node.interface_names(),
            controllable: false,
        })
        .expect("a sender the node can describe");

    let first = match Advertisement::start(Arc::clone(&first_node), &first_name, here) {
        Ok(advertisement) => Arc::new(advertisement),
        Err(error) => {
            eprintln!("skipped: this machine's mDNS daemon would not register ({error})");
            return;
        }
    };

    let directory = NodeDirectory::start(Some(Arc::clone(&first)), here);
    assert!(
        directory.directory().supported,
        "this build linked DNS-SD, so the page must not be told otherwise"
    );

    // Found, resolved, version picked, and read — with no address typed
    // anywhere in this test.
    let found = wait_for(&directory, "this machine's own node to be read", |nodes| {
        nodes
            .iter()
            .any(|node| node.name == first_name && node.reachable)
    });
    let node = find(&found, &first_name);
    assert_eq!(node.port, FIRST_PORT);
    assert_eq!(node.api_version.as_deref(), Some("v1.3"));
    assert_eq!(
        node.senders,
        Some(1 + lunalux_config::DEFAULT_SENDER_ROWS.len()),
        "the sender registered above, beside the standing Pattern senders every LunaLux \
         machine offers (M6-07, N of them at G-02, named at ADR 0024)"
    );
    assert_eq!(
        node.receivers,
        Some(0),
        "the engine advertises no viewer receivers of its own (V-06): LunaLux Viewer's \
         windows register their own, and only once they exist"
    );
    assert!(node.is_self, "this is the node this process is advertising");
    assert!(node.publishes_counters, "a LunaLux node advertises ver_*");
    assert_eq!(
        found.iter().filter(|n| n.name == first_name).count(),
        1,
        "a machine with several interfaces lists one node, not one per interface"
    );

    // The case the sprint exists for.
    let Some(second_node) = host("second", SECOND_PORT) else {
        return;
    };
    let second =
        Advertisement::start(second_node, &second_name, here).expect("a second registration");
    let both = wait_for(&directory, "both nodes to be listed", |nodes| {
        nodes.iter().any(|n| n.name == first_name)
            && nodes.iter().any(|n| n.name == second_name && n.reachable)
    });
    let other = find(&both, &second_name);
    assert_eq!(other.port, SECOND_PORT);
    assert_eq!(
        other.senders,
        Some(lunalux_config::DEFAULT_SENDER_ROWS.len()),
        "nothing registered on that one beyond the Pattern senders it ships with"
    );
    assert!(!other.is_self, "the other node is not this one");
    assert_ne!(
        find(&both, &first_name).endpoint,
        other.endpoint,
        "two nodes on one machine are told apart by their ports"
    );

    // Unplugged.
    drop(second);
    let left = wait_for(&directory, "the second node to disappear", |nodes| {
        !nodes.iter().any(|n| n.name == second_name)
    });
    assert!(
        left.iter().any(|n| n.name == first_name),
        "the first node is still there"
    );
}
