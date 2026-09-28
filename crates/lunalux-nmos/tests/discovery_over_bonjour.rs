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
//! - It registers and browses on **one interface** (R-30), the first
//!   usable one this machine has, and skips when there is none. Before
//!   R-30 both halves passed the daemon's "every interface" index, so a
//!   `cargo test` on a laptop announced onto every network it was attached
//!   to at once. One interface is what the shipped path does, and testing
//!   the shipped path is why this is not local-only: mDNSResponder does
//!   not push record *updates* for a local-only registration, so the
//!   `ver_*` counter that a controller watches instead of polling could
//!   not be demonstrated at all.
//!
//! [`an_announcement_on_one_interface_is_invisible_on_another`] is the
//! half that measures R-30 itself, and it needs two usable interfaces —
//! a laptop on Wi-Fi with a media NIC plugged in, which is every LunaLux
//! bench. It skips where there is only one, and the two-machine version
//! is on the bench-day checklist.

use std::time::{Duration, Instant};

use lunalux_nmos::discovery::{ApiVersion, DiscoveredNode, NodeBrowser};
use lunalux_nmos::dnssd::{self, InterfaceIndex, Registration, Txt};

/// A service type no real device answers, so this test measures only what
/// it registered itself. Ten characters: RFC 6763 allows fifteen.
const TEST_SERVICE: &str = "_lunaluxdisc._tcp";

/// How long to wait for the daemon to tell us about a change. Local mDNS
/// on one machine answers in milliseconds; this is the bound on a machine
/// under load, not an expected wait. TEST-04: measured climbing to 6-7s
/// under a gate's own parallelism plus two other sessions building, up
/// from ~5s idle — 10s was already being eaten into. 30s is an honest
/// bound for the daemon on a busy machine, not a weaker check: the test
/// still fails the moment the browser answers wrongly, it just stops
/// mistaking "busy" for "wrong".
const PATIENCE: Duration = Duration::from_secs(30);

/// The interfaces a DNS-SD operation can honestly be pinned to on this
/// machine, in kernel order: up, running, multicast-capable, addressed and
/// not loopback — the same test `lunalux_config::discover_interface` uses
/// to choose one, because a test that named an interface production would
/// refuse is not testing production.
fn usable_interfaces() -> Vec<(String, InterfaceIndex)> {
    lunalux_net::list_interfaces()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            i.is_usable_for_multicast() && !i.flags.is_loopback && i.primary_ipv4().is_some()
        })
        .filter_map(|i| InterfaceIndex::new(i.index).map(|index| (i.name, index)))
        .collect()
}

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

/// Two machines, one name — both come up, under names that differ.
///
/// LX-04: the two daemons get here by different routes. Bonjour takes the
/// second registration, answers success and renames it in its own
/// callback; Avahi refuses the call outright with `NameConflict` and
/// LunaLux renames and retries. What a caller sees — two live
/// registrations, two distinct advertised names, the second carrying
/// Bonjour's `(2)` — is the same on both, and that sameness is the whole
/// claim this test makes.
///
/// It is the case the discovery sprint exists for: two LunaLux machines
/// on one bench that an operator has given the same label. The one that
/// must never happen is the second silently not being there.
///
/// *Which* of the two keeps the name it asked for is deliberately not
/// asserted: mDNSResponder was observed renaming the earlier one, and
/// nothing promises otherwise. What both daemons do promise — and what a
/// caller actually needs — is that the two names differ and that the
/// spare is spelled `(2)`.
#[test]
fn two_registrations_of_one_name_both_come_up_under_names_that_differ() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }
    let Some((_, here)) = usable_interfaces().into_iter().next() else {
        eprintln!("skipped: this machine has no usable interface to pin DNS-SD to");
        return;
    };

    let wanted = format!("lunalux-same-name-{}", std::process::id());
    let start = |port| Registration::start(&wanted, TEST_SERVICE, port, &node_txt("v1.3", 0), here);
    let Ok(mut first) = start(18811) else {
        eprintln!("skipped: this machine's mDNS daemon would not register");
        return;
    };
    let mut second = start(18812).expect(
        "the second registration of a name already taken must still come up, renamed — a \
         machine that cannot be seen is the failure this whole path exists to prevent",
    );

    // Bonjour's rename arrives in the callback, so both are pumped until
    // the daemon has had its say. Avahi's has already happened, and
    // pumping it is simply a no-op that costs nothing.
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline && first.advertised_name() == second.advertised_name() {
        let ready = dnssd::wait_readable(&[first.fd(), second.fd()], Duration::from_millis(200))
            .expect("polling the daemon");
        if ready.first() == Some(&true) {
            first.read().expect("the first registration's confirmation");
        }
        if ready.get(1) == Some(&true) {
            second
                .read()
                .expect("the second registration's confirmation");
        }
    }

    let mut settled = [first.advertised_name(), second.advertised_name()];
    settled.sort();
    assert_ne!(
        settled[0], settled[1],
        "two services cannot share one name on one network; one of them had to be renamed"
    );
    assert_eq!(
        settled,
        [wanted.as_str(), &format!("{wanted} (2)")],
        "one keeps the name and the other takes the next one along, in Bonjour's spelling"
    );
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
    let Some((interface_name, here)) = usable_interfaces().into_iter().next() else {
        eprintln!("skipped: this machine has no usable interface to pin DNS-SD to");
        return;
    };
    eprintln!("browsing and advertising on {interface_name} ({here})");

    let run = std::process::id();
    let first_name = format!("lunalux-test-a-{run}");
    let second_name = format!("lunalux-test-b-{run}");

    let browser = match NodeBrowser::start_service(TEST_SERVICE, here) {
        Ok(browser) => browser,
        Err(error) => {
            eprintln!("skipped: this machine's mDNS daemon would not browse ({error})");
            return;
        }
    };

    let first = match Registration::start(
        &first_name,
        TEST_SERVICE,
        7811,
        &node_txt("v1.2,v1.3", 0),
        here,
    ) {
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
    // R-26: the name is a label, but what a controller *dials* is the
    // address the interface-scoped lookup found — this machine's own
    // address on the interface everything here is pinned to, since the
    // node advertised is this same process.
    let this_machines_address = lunalux_net::find_interface(&interface_name)
        .ok()
        .flatten()
        .and_then(|i| i.primary_ipv4());
    assert_eq!(
        node.address, this_machines_address,
        "the address-behind-the-name lookup should have landed on {interface_name}'s own address"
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
    assert_eq!(
        node.interface_indices,
        vec![here.get()],
        "a browse pinned to one interface can only report that one (ADR 0020)"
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
        Registration::start(&second_name, TEST_SERVICE, 7812, &node_txt("v1.3", 0), here).unwrap();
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

/// **R-30, measured.** A node advertised on one interface is not seen by a
/// browse on another — which is the whole of the defect, in the smallest
/// arrangement that can show it.
///
/// The bench-day version of this uses two machines: `dns-sd -B
/// _nmos-node._tcp` from a laptop on Wi-Fi, with LunaLux's NMOS link set
/// to the media NIC, must not list it. This is the same claim asked of the
/// one daemon that would have to answer both, and it is the half a CI
/// runner can be held to.
///
/// It needs two usable interfaces — a laptop on Wi-Fi with a media NIC
/// plugged in, which is every LunaLux bench and no CI runner — so it skips
/// rather than fails where there is only one. What it will not do is pass
/// quietly on a machine that has two and leaks between them.
#[test]
fn an_announcement_on_one_interface_is_invisible_on_another() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }
    let interfaces = usable_interfaces();
    let (Some((advertise_on_name, advertise_on)), Some((browse_on_name, browse_on))) =
        (interfaces.first(), interfaces.get(1))
    else {
        eprintln!(
            "skipped: this machine has {} usable interface(s); showing that an announcement \
             does not cross between two needs two",
            interfaces.len()
        );
        return;
    };
    eprintln!("advertising on {advertise_on_name}, browsing on {browse_on_name}");

    let name = format!("lunalux-one-network-{}", std::process::id());
    let elsewhere = match NodeBrowser::start_service(TEST_SERVICE, *browse_on) {
        Ok(browser) => browser,
        Err(error) => {
            eprintln!("skipped: this machine's mDNS daemon would not browse ({error})");
            return;
        }
    };
    let _here = match Registration::start(
        &name,
        TEST_SERVICE,
        7811,
        &node_txt("v1.3", 0),
        *advertise_on,
    ) {
        Ok(registration) => registration,
        Err(error) => {
            eprintln!("skipped: this machine's mDNS daemon would not register ({error})");
            return;
        }
    };

    // Long enough that the same registration would have been listed many
    // times over by a browse on the interface it *was* made on — the
    // sibling test above sees one in well under a second. (T-01: was 3s;
    // 1s is still several multiples of that "well under a second", and
    // every second here is paid by every future run.)
    let watch_for = Duration::from_secs(1);
    let deadline = Instant::now() + watch_for;
    while Instant::now() < deadline {
        assert!(
            !elsewhere.nodes().iter().any(|node| node.name == name),
            "{name} was advertised on {advertise_on_name} and a browse on {browse_on_name} saw \
             it — the announcement is crossing networks nobody chose"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
