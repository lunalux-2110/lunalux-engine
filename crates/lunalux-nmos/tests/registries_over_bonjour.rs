//! Finding registries on the real mDNS daemon, ordering them, and moving
//! between them — the discovery half of N-04.
//!
//! The same two honesty rules as `discovery_over_bonjour.rs`, and for the
//! same reasons:
//!
//! - It advertises **private service types**, not the real
//!   `_nmos-registration._tcp` / `_nmos-register._tcp`. A developer's
//!   bench or a CI machine may well have a real registry on it — this one
//!   did, which is how the duplicate-advertisement behaviour below was
//!   found — and a test whose result depends on what else is running is
//!   not a test.
//! - It **skips rather than fails** where there is no DNS-SD to call, and
//!   where the daemon will not start an operation at all. What it will not
//!   do is pass quietly when the daemon is there and answers wrongly.
//!
//! What is deliberately *not* here: talking to a registry. That is
//! `RegistrationApi`'s own unit tests (a fake transport, no network) and
//! the N-04 acceptance run against the AMWA reference registry, recorded
//! in the brief's SESSION-NOTES. This file is only about *finding* one.

use std::time::{Duration, Instant};

use lunalux_nmos::dnssd::{self, InterfaceIndex, Registration, Txt};
use lunalux_nmos::registration::{RegistryAddress, RegistrySource};
use lunalux_nmos::{DiscoveredNode, NodeBrowser};

/// Two service types no real registry answers to, standing in for the two
/// a real one does. Both inside RFC 6763's fifteen characters, which the
/// longer of the real pair is not.
const LONG_STANDIN: &str = "_lunaluxregl._tcp";
const SHORT_STANDIN: &str = "_lunaluxregs._tcp";

/// TEST-04: matches `discovery_over_bonjour`'s `PATIENCE` — the same
/// daemon, the same gate, the same reason to give it a busy machine's
/// honest wall clock rather than an idle one's.
const PATIENCE: Duration = Duration::from_secs(30);

fn usable_interface() -> Option<InterfaceIndex> {
    lunalux_net::list_interfaces()
        .unwrap_or_default()
        .into_iter()
        .find(|i| i.is_usable_for_multicast() && !i.flags.is_loopback && i.primary_ipv4().is_some())
        .and_then(|i| InterfaceIndex::new(i.index))
}

fn registry_txt(priority: Option<u32>) -> Txt {
    let mut txt = Txt::new();
    txt.set("txtvers", "1")
        .set("api_proto", "http")
        .set("api_auth", "false")
        .set("api_ver", "v1.0,v1.1,v1.2,v1.3");
    if let Some(priority) = priority {
        txt.set("pri", &priority.to_string());
    }
    txt
}

/// Waits for the browsed list to satisfy `want`.
fn wait_for(
    browser: &NodeBrowser,
    what: &str,
    want: impl Fn(&[DiscoveredNode]) -> bool,
) -> Vec<DiscoveredNode> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let found = browser.nodes();
        if want(&found) {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "waited {PATIENCE:?} for {what}; showing {:?}{}",
            found.iter().map(|n| n.name.clone()).collect::<Vec<_>>(),
            browser
                .fault()
                .map(|fault| format!(" (the browse faulted: {fault})"))
                .unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The `pri` a registry advertises is what orders it for failover, and it
/// has to survive the whole journey — TXT record, daemon, browse, and the
/// address the registrar sorts on. A `pri` that arrived as `None` would
/// silently make every registry equal.
#[test]
fn a_registrys_priority_survives_the_round_trip_through_the_daemon() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }
    let Some(interface) = usable_interface() else {
        eprintln!("skipped: no usable interface to pin a registration to");
        return;
    };

    let unique = format!("n04-pri-{}", std::process::id());
    let preferred = format!("{unique}-preferred");
    let backup = format!("{unique}-backup");

    let Ok(_preferred) = Registration::start(
        &preferred,
        LONG_STANDIN,
        8010,
        &registry_txt(Some(10)),
        interface,
    ) else {
        eprintln!("skipped: the daemon would not register a service");
        return;
    };
    let Ok(_backup) = Registration::start(
        &backup,
        LONG_STANDIN,
        8013,
        &registry_txt(Some(120)),
        interface,
    ) else {
        eprintln!("skipped: the daemon would not register a second service");
        return;
    };

    let Ok(browser) = NodeBrowser::start_service(LONG_STANDIN, interface) else {
        eprintln!("skipped: the daemon would not start a browse");
        return;
    };

    let found = wait_for(&browser, "both advertised registries", |found| {
        [&preferred, &backup]
            .iter()
            .all(|name| found.iter().any(|node| node.name == **name))
    });

    let mut registries: Vec<RegistryAddress> = found
        .iter()
        .filter(|node| node.name.starts_with(&unique))
        .filter_map(RegistryAddress::discovered)
        .collect();
    registries.sort_by_key(|registry| registry.priority.unwrap_or(100));

    assert_eq!(registries.len(), 2, "{registries:#?}");
    assert_eq!(registries[0].priority, Some(10), "{registries:#?}");
    assert_eq!(registries[0].port, 8010);
    assert_eq!(registries[0].source, RegistrySource::Discovered);
    // ≥100 is the specification's passive backup, and it has to sort last
    // rather than being indistinguishable from an unstated priority.
    assert_eq!(registries[1].priority, Some(120), "{registries:#?}");
    assert_eq!(registries[1].port, 8013);

    // The version spoken is negotiated from what it advertised, never
    // assumed — the same rule the node browse follows.
    assert_eq!(registries[0].api_version.to_string(), "v1.3");
}

/// A registry that advertises under **both** names IS-04 has used for the
/// Registration API is one registry, not two to fail over between.
///
/// This is not hypothetical: the AMWA reference registry publishes
/// `_nmos-registration._tcp` *and* `_nmos-register._tcp` for the same API
/// on the same port, because v1.3 renamed the service type (RFC 6763 caps
/// a service name at fifteen characters and `nmos-registration` is
/// seventeen). A node that counted them separately would hold one
/// registration and believe it had a spare.
#[test]
fn one_registry_advertised_under_both_names_is_one_registry() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }
    let Some(interface) = usable_interface() else {
        eprintln!("skipped: no usable interface to pin a registration to");
        return;
    };

    let name = format!("n04-both-{}", std::process::id());
    // One registry, one port, announced under each spelling.
    let Ok(_long) = Registration::start(
        &name,
        LONG_STANDIN,
        8010,
        &registry_txt(Some(10)),
        interface,
    ) else {
        eprintln!("skipped: the daemon would not register a service");
        return;
    };
    let Ok(_short) = Registration::start(
        &name,
        SHORT_STANDIN,
        8010,
        &registry_txt(Some(10)),
        interface,
    ) else {
        eprintln!("skipped: the daemon would not register a second service");
        return;
    };

    let (Ok(long), Ok(short)) = (
        NodeBrowser::start_service(LONG_STANDIN, interface),
        NodeBrowser::start_service(SHORT_STANDIN, interface),
    ) else {
        eprintln!("skipped: the daemon would not start a browse");
        return;
    };

    let is_ours = |found: &[DiscoveredNode]| found.iter().any(|node| node.name == name);
    wait_for(&long, "the registry under its long name", is_ours);
    wait_for(&short, "the registry under its short name", is_ours);

    // Both browses found it, so a naive merge would hand the registrar two
    // candidates…
    let merged: Vec<RegistryAddress> = long
        .nodes()
        .iter()
        .chain(short.nodes().iter())
        .filter(|node| node.name == name)
        .filter_map(RegistryAddress::discovered)
        .collect();
    assert_eq!(merged.len(), 2, "the two browses should each have found it");

    // …and they are the same address, which is what makes them one
    // registry. This is the property `RegistryBrowser::registries`
    // deduplicates on, checked here against what the daemon actually
    // answers rather than against a hand-written pair.
    assert_eq!(
        merged[0].endpoint(),
        merged[1].endpoint(),
        "the same registry under two names resolved to two addresses: {merged:#?}"
    );
}

/// A registry that goes away stops being a candidate — the event the
/// registrar turns into a failover.
#[test]
fn a_registry_that_stops_advertising_leaves_the_list() {
    if !dnssd::SUPPORTED {
        eprintln!("skipped: this platform has no DNS-SD API linked");
        return;
    }
    let Some(interface) = usable_interface() else {
        eprintln!("skipped: no usable interface to pin a registration to");
        return;
    };

    let name = format!("n04-gone-{}", std::process::id());
    let Ok(registration) = Registration::start(
        &name,
        LONG_STANDIN,
        8010,
        &registry_txt(Some(10)),
        interface,
    ) else {
        eprintln!("skipped: the daemon would not register a service");
        return;
    };
    let Ok(browser) = NodeBrowser::start_service(LONG_STANDIN, interface) else {
        eprintln!("skipped: the daemon would not start a browse");
        return;
    };

    wait_for(&browser, "the registry to appear", |found| {
        found.iter().any(|node| node.name == name)
    });

    // Withdrawing the advertisement is what a registry being switched off
    // looks like to everybody watching.
    drop(registration);

    wait_for(&browser, "the registry to go", |found| {
        !found.iter().any(|node| node.name == name)
    });
}
