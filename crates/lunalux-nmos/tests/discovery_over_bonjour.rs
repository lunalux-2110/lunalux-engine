//! Discovery against the machine's real mDNS daemon.
//!
//! The brief's own offline path is `dns-sd -R` standing in for a device
//! while the bench is away. This is that, with our own advertiser in place
//! of the command-line tool: two fake nodes are registered, browsed,
//! resolved, read, changed and withdrawn, so browse/resolve/TXT/removal
//! and — the criterion this sprint exists for — **two nodes at once** are
//! demonstrated without any hardware and without a second machine.
//!
//! Two deliberate choices keep it honest in CI:
//!
//! - It advertises a **private service type**, not `_nmos-node._tcp`. A
//!   developer's bench or a shared CI network may well have real NMOS
//!   devices on it, and a test whose result depends on what is plugged in
//!   somewhere is not a test.
//! - It **skips rather than fails** where there is no DNS-SD to call
//!   (`dnssd::SUPPORTED` is false off macOS today) and where the daemon
//!   refuses to start an operation at all. What it will not do is pass
//!   quietly when the daemon *is* there and answers wrongly.

use std::time::{Duration, Instant};

use lunalux_nmos::discovery::{ApiVersion, DiscoveredNode, NodeBrowser};
use lunalux_nmos::dnssd::{self, Registration, Txt};

/// A service type no real device answers, so this test measures only what
/// it registered itself. Ten characters: RFC 6763 allows fifteen.
const TEST_SERVICE: &str = "_lunaluxdisc._tcp";

/// How long to wait for the daemon to tell us about a change. Local mDNS
/// on one machine answers in milliseconds; this is the bound on a machine
/// under load, not an expected wait.
const PATIENCE: Duration = Duration::from_secs(10);

fn node_txt(versions: &str, senders: u8) -> Txt {
    let mut txt = Txt::new();
    txt.set("txtvers", "1")
        .set("api_proto", "http")
        .set("api_auth", "false")
        .set("api_ver", versions)
        .set("ver_slf", "0")
        .set("ver_dvc", "0")
        .set("ver_snd", &senders.to_string())
        .set("ver_rcv", "0");
    txt
}

/// Waits until `want` is true of the browsed list, then returns it.
fn wait_for(
    browser: &NodeBrowser,
    what: &str,
    want: impl Fn(&[DiscoveredNode]) -> bool,
) -> Vec<DiscoveredNode> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let nodes = browser.nodes();
        if want(&nodes) {
            return nodes;
        }
        if Instant::now() >= deadline {
            panic!(
                "waited {PATIENCE:?} for {what}; the browser is showing {:?}{}",
                nodes.iter().map(|n| n.name.clone()).collect::<Vec<_>>(),
                browser
                    .fault()
                    .map(|fault| format!(" (the browse faulted: {fault})"))
                    .unwrap_or_default(),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn find<'a>(nodes: &'a [DiscoveredNode], name: &str) -> &'a DiscoveredNode {
    nodes
        .iter()
        .find(|node| node.name == name)
        .unwrap_or_else(|| panic!("no node called {name} in {nodes:#?}"))
}

#[test]
fn two_advertised_nodes_are_found_read_watched_and_lost_again() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }

    // Names unique to this process, so a stale registration from an
    // interrupted run — or two runs at once — cannot be mistaken for this
    // one's.
    let run = std::process::id();
    let first_name = format!("lunalux-test-a-{run}");
    let second_name = format!("lunalux-test-b-{run}");

    let browser = match NodeBrowser::start_service(TEST_SERVICE) {
        Ok(browser) => browser,
        Err(error) => {
            eprintln!("skipped: this machine's mDNS daemon would not browse ({error})");
            return;
        }
    };

    let first =
        match Registration::start(&first_name, TEST_SERVICE, 7811, &node_txt("v1.2,v1.3", 0)) {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("skipped: this machine's mDNS daemon would not register ({error})");
                return;
            }
        };

    let found = wait_for(&browser, "the first node to appear", |nodes| {
        nodes.iter().any(|node| node.name == first_name)
    });
    let node = find(&found, &first_name);

    // Everything the acceptance criterion asks a listing to show, none of
    // it configured anywhere: name, host, port, versions.
    assert_eq!(node.port, 7811, "the advertised port, resolved back");
    assert!(
        node.host.ends_with(".local."),
        "a node resolves to a hostname, not an address: {}",
        node.host
    );
    assert_eq!(
        node.api_versions,
        vec![ApiVersion::new(1, 2), ApiVersion::new(1, 3)]
    );
    assert_eq!(
        node.api_version(),
        Some(ApiVersion::new(1, 3)),
        "the highest version both sides know"
    );
    assert_eq!(node.api_proto, "http");
    assert!(!node.api_auth);
    assert_eq!(node.counters.expect("ver_* counters").sender, 0);
    assert!(
        !node.interface_indices.is_empty(),
        "a found node was seen on at least one interface"
    );
    assert_eq!(
        node.interface_indices.len(),
        node.interface_indices
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        "a node is listed once per interface at most, never twice for one"
    );

    // The second peer. This is the case the sprint exists for: a bench
    // that grows without anyone typing an address.
    let second =
        Registration::start(&second_name, TEST_SERVICE, 7812, &node_txt("v1.3", 0)).unwrap();
    let both = wait_for(&browser, "both nodes to be listed", |nodes| {
        nodes.iter().any(|n| n.name == first_name) && nodes.iter().any(|n| n.name == second_name)
    });
    assert_eq!(find(&both, &second_name).port, 7812);
    assert_ne!(
        find(&both, &first_name).endpoint(),
        find(&both, &second_name).endpoint(),
        "two nodes on one machine are told apart by their ports"
    );

    // A `ver_*` counter moving is what a controller watches instead of
    // polling every node's API.
    let generation = browser.generation();
    first.update_txt(&node_txt("v1.2,v1.3", 9)).unwrap();
    let after = wait_for(&browser, "the sender counter to move", |nodes| {
        nodes
            .iter()
            .any(|n| n.name == first_name && n.counters.is_some_and(|c| c.sender == 9))
    });
    assert!(
        browser.generation() > generation,
        "a TXT change is a change worth waking a controller for"
    );
    assert!(
        find(&after, &first_name).changes > 0,
        "the node counts its own changes"
    );

    // Unplugging one leaves the other. Withdrawing the registration is
    // what a device losing power or its cable looks like from here.
    drop(second);
    let left = wait_for(&browser, "the second node to disappear", |nodes| {
        !nodes.iter().any(|n| n.name == second_name)
    });
    assert!(
        left.iter().any(|n| n.name == first_name),
        "the first node is still there"
    );

    drop(first);
    wait_for(&browser, "the first node to disappear too", |nodes| {
        !nodes.iter().any(|n| n.name == first_name)
    });
}
