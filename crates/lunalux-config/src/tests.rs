//! Tests for the settings crate.
//!
//! **None of these read the machine's real settings file.** Every test
//! either builds a [`Config`] in code, parses a TOML string, or writes into
//! a directory it made under `std::env::temp_dir()`. That is deliberate and
//! it is the crate's promise: `cargo test` on a machine whose
//! `~/Library/Application Support/LunaLux/config.toml` says something
//! unusual behaves exactly like `cargo test` on a machine with no settings
//! file at all. The two entry points that *would* read it —
//! [`Config::open`] and [`Config::open_or_create`] — are called from tools'
//! `main`, never from a test.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;

use lunalux_net::{Interface, InterfaceFlags, InterfaceSelector};

use super::*;

/// A machine described from nothing, for the interface-dependent checks.
fn iface(name: &str, addresses: &[Ipv4Addr], up: bool, multicast: bool) -> Interface {
    Interface {
        name: name.to_string(),
        index: 1,
        ipv4: addresses.to_vec(),
        netmask: Vec::new(),
        flags: InterfaceFlags {
            is_up: up,
            is_running: up,
            is_loopback: name.starts_with("lo"),
            supports_multicast: multicast,
        },
        mtu: Some(1500),
        mac: None,
    }
}

fn a_machine() -> Vec<Interface> {
    vec![
        iface("lo0", &[Ipv4Addr::LOCALHOST], true, true),
        iface("en0", &[], false, true),
        iface("en7", &[Ipv4Addr::new(10, 9, 9, 5)], true, true),
    ]
}

/// The two-NIC box LX-03 was written for: a management port carrying the
/// default route, and an isolated media port that carries none.
///
/// Kernel order puts the management port first, which is exactly why
/// kernel order alone was the wrong rule — it chose the one interface that
/// cannot see a 2110 flow.
fn a_two_nic_media_box() -> Vec<Interface> {
    vec![
        iface("lo", &[Ipv4Addr::LOCALHOST], true, true),
        iface("eno1", &[Ipv4Addr::new(192, 168, 1, 210)], true, true),
        iface("ens6", &[Ipv4Addr::new(10, 0, 0, 155)], true, true),
    ]
}

#[test]
fn discovery_prefers_the_nic_with_no_default_route() {
    let picked = pick_interface(&a_two_nic_media_box(), &["eno1".to_string()]);
    assert_eq!(
        picked.as_deref(),
        Some("ens6"),
        "the media NIC is the one the world cannot be reached through"
    );
}

/// The tie-break must not fire when there is nothing to break.
///
/// A laptop's only usable NIC holds the default route, and it is still the
/// right answer — "not the default route" is a preference among
/// candidates, never a requirement. This is the case that would regress
/// into "discovers nothing" if the filter were applied as a hard rule.
#[test]
fn a_single_homed_machine_still_picks_its_only_nic() {
    let one = vec![
        iface("lo0", &[Ipv4Addr::LOCALHOST], true, true),
        iface("en0", &[Ipv4Addr::new(192, 168, 1, 209)], true, true),
    ];
    assert_eq!(
        pick_interface(&one, &["en0".to_string()]).as_deref(),
        Some("en0")
    );
}

/// An empty routing table is "no opinion" — every non-Linux platform's
/// answer today — and must leave the pre-LX-03 choice untouched.
///
/// This is the macOS-is-byte-for-byte guard: the fixture and the expected
/// answer are the ones the old kernel-order rule gave.
#[test]
fn no_routing_information_falls_back_to_kernel_order() {
    assert_eq!(pick_interface(&a_machine(), &[]).as_deref(), Some("en7"));
    assert_eq!(
        pick_interface(&a_two_nic_media_box(), &[]).as_deref(),
        Some("eno1"),
        "with no opinion, the first usable interface wins as it always did"
    );
}

/// Down interfaces, address-less interfaces and loopback are still
/// excluded, and a default-route-free interface does not buy its way past
/// them.
#[test]
fn the_tie_break_never_promotes_an_unusable_interface() {
    let machine = vec![
        // Loopback has no default route, and must still never win.
        iface("lo0", &[Ipv4Addr::LOCALHOST], true, true),
        // Down, and route-free.
        iface("ens1", &[Ipv4Addr::new(10, 0, 0, 1)], false, true),
        // Up and route-free but with no address to join a group on.
        iface("ens2", &[], true, true),
        // Up, addressed, multicast — but carrying the default route.
        iface("eno1", &[Ipv4Addr::new(192, 168, 1, 210)], true, true),
    ];
    assert_eq!(
        pick_interface(&machine, &["eno1".to_string()]).as_deref(),
        Some("eno1"),
        "the only usable NIC wins even though it is the routed one"
    );
}

/// A machine with nothing usable discovers nothing, rather than inventing
/// a name — the state `NetworkSettings::interface: None` exists to mean.
#[test]
fn a_machine_with_no_usable_nic_discovers_nothing() {
    let machine = vec![iface("lo0", &[Ipv4Addr::LOCALHOST], true, true)];
    assert_eq!(pick_interface(&machine, &[]), None);
    assert_eq!(pick_interface(&[], &["eno1".to_string()]), None);
}

fn temp_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-config-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    dir.join("config.toml")
}

// ------------------------------------------------------------- precedence

#[test]
fn a_flag_beats_the_file_which_beats_discovery_which_beats_the_default() {
    // 4. Built-in default: nothing chosen, so the kernel decides.
    let plain = Config::default();
    assert_eq!(plain.interface(None), None);
    assert_eq!(
        plain.interface_selector(None),
        InterfaceSelector::Default,
        "with nothing set, sockets fall back to the kernel's choice"
    );

    // 3. Discovery fills the gap, and skips the loopback and the
    //    unplugged interface to do it.
    let discovered = Config::filled_from(&a_machine());
    assert_eq!(discovered.interface(None).as_deref(), Some("en7"));

    // 2. The file outranks discovery: fill_gaps leaves a set value alone.
    let mut from_file = Config::default();
    from_file.network.interface = Some("en3".into());
    from_file.fill_gaps(&a_machine());
    assert_eq!(from_file.interface(None).as_deref(), Some("en3"));

    // 1. An explicit flag outranks all of it.
    assert_eq!(from_file.interface(Some("en9")).as_deref(), Some("en9"));
    assert_eq!(
        from_file.interface_selector(Some("en9")),
        InterfaceSelector::Name("en9".into())
    );
}

#[test]
fn an_empty_flag_is_not_a_choice() {
    let mut config = Config::default();
    config.network.interface = Some("en7".into());
    assert_eq!(config.interface(Some("   ")).as_deref(), Some("en7"));
}

#[test]
fn each_half_of_the_device_endpoint_resolves_on_its_own() {
    let mut config = Config::default();
    config.device.address = "10.9.9.2".into();
    config.device.port = 8090;

    assert_eq!(
        config.device_endpoint(None, None),
        ("10.9.9.2".to_string(), 8090)
    );
    assert_eq!(
        config.device_endpoint(None, Some(80)),
        ("10.9.9.2".to_string(), 80),
        "--device-port alone must not require repeating the address"
    );
    assert_eq!(
        config.device_endpoint(Some("box.local"), None),
        ("box.local".to_string(), 8090)
    );
}

#[test]
fn destinations_come_from_the_ranges_unless_a_flag_says_otherwise() {
    let config = Config::default();
    assert_eq!(
        config.send_destination(None),
        SocketAddrV4::new(DEFAULT_FIRST_GROUP, DEFAULT_RTP_PORT)
    );
    let explicit = SocketAddrV4::new(Ipv4Addr::new(239, 20, 20, 1), 6000);
    assert_eq!(config.send_destination(Some(explicit)), explicit);

    assert_eq!(
        config.receive_destination(None, None),
        SocketAddrV4::new(DEFAULT_FIRST_GROUP, DEFAULT_RTP_PORT)
    );
    assert_eq!(
        config.receive_destination(Some(Ipv4Addr::new(239, 1, 1, 1)), None),
        SocketAddrV4::new(Ipv4Addr::new(239, 1, 1, 1), 5004),
        "an address given without a port still uses the configured port"
    );
}

#[test]
fn the_registry_is_absent_until_something_names_one() {
    let mut config = Config::default();
    assert_eq!(config.registry_endpoint(None, None), None);
    config.registry.address = Some("registry.local".into());
    assert_eq!(
        config.registry_endpoint(None, None).as_deref(),
        Some("registry.local:8235")
    );
    assert_eq!(
        config.registry_endpoint(Some("other"), Some(80)).as_deref(),
        Some("other:80")
    );
}

/// ADR 0023's first sentence, as a test: **off by default**. A bench that
/// started a registry by itself would put a second one on every plant that
/// already has one.
#[test]
fn this_machine_hosts_no_registry_until_it_is_told_to() {
    let config = Config::default();
    assert!(!config.registry.serve);
    assert_eq!(config.registry.serve_on(None), None);
    assert_eq!(config.registry.serve_port, 8235);
}

#[test]
fn hosting_a_registry_is_two_keys_and_they_round_trip() {
    let (config, warnings) = Config::from_toml(
        "[registry]\n\
         serve = true\n\
         serve_port = 9000\n",
    )
    .expect("both keys parse");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(config.registry.serve);
    assert_eq!(config.registry.serve_on(None), Some(9000));

    let (again, warnings) = Config::from_toml(&config.to_toml()).expect("it reads back");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(again.registry, config.registry);
}

/// Hosting a registry and using one are separate facts (ADR 0023), so a
/// machine may serve its own and still be told to register with another.
/// Reading `serve` as "and therefore use it" would decide that for an
/// operator.
#[test]
fn hosting_a_registry_does_not_decide_which_one_to_use() {
    let (config, warnings) = Config::from_toml(
        "[registry]\n\
         address = \"master.example\"\n\
         port = 80\n\
         serve = true\n\
         serve_port = 8235\n",
    )
    .expect("all four keys parse");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(config.registry.serve_on(None), Some(8235));
    assert_eq!(
        config.registry_endpoint(None, None).as_deref(),
        Some("master.example:80"),
        "the node still registers where it was told to"
    );
}

/// The flag is the command line's stateless override and wins, because a
/// flag is something somebody typed just now and the file is what the
/// machine was left set to.
#[test]
fn the_registry_port_flag_beats_the_file() {
    let mut config = Config::default();
    assert_eq!(
        config.registry.serve_on(Some(9999)),
        Some(9999),
        "a flag hosts one on a machine whose settings say not to"
    );
    config.registry.serve = true;
    config.registry.serve_port = 8235;
    assert_eq!(config.registry.serve_on(Some(9999)), Some(9999));
    assert_eq!(config.registry.serve_on(None), Some(8235));
}

#[test]
fn a_serve_port_that_is_not_a_port_is_a_named_problem() {
    let error =
        Config::from_toml("[registry]\nserve_port = 70000\n").expect_err("70000 is not a port");
    let said = error.to_string();
    assert!(said.contains("registry.serve_port"), "{said}");
    assert!(said.contains("70000"), "{said}");

    let error =
        Config::from_toml("[registry]\nserve = \"yes\"\n").expect_err("a switch is true or false");
    let said = error.to_string();
    assert!(said.contains("registry.serve"), "{said}");
    assert!(said.contains("true or false"), "{said}");
}

#[test]
fn this_machines_node_is_a_setting_rather_than_a_constant() {
    let (config, warnings) = Config::from_toml(
        "[node]\n\
         port = 7900\n\
         label = \"Rack 3 sender\"\n",
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(config.node_port(None), 7900);
    assert_eq!(config.node_port(Some(8000)), 8000, "a flag still wins");
    assert_eq!(config.node_label("10.9.9.5"), "Rack 3 sender");
}

/// ADR 0020's two normal cases, and the absence of a third. NMOS over the
/// media network is the likelier one for a couple of Macs on a switch;
/// NMOS on its own network is how a large facility is built. What there is
/// no way to express is "everywhere", which is what LunaLux was doing
/// before R-30.
#[test]
fn the_nmos_link_is_the_media_network_until_something_says_otherwise() {
    let (config, warnings) = Config::from_toml(
        "[network]\n\
         interface = \"en7\"\n\
         [node]\n\
         interface = \"en0\"\n",
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(config.node_interface().as_deref(), Some("en0"));
    assert_eq!(
        config.interface(None).as_deref(),
        Some("en7"),
        "out-of-band control must not move where the video goes"
    );

    // The default, and the one a single-NIC machine writes nothing for.
    let (shared, _) = Config::from_toml("[network]\ninterface = \"en7\"\n").unwrap();
    assert_eq!(shared.node.interface, None, "unset is the stored form");
    assert_eq!(shared.node_interface().as_deref(), Some("en7"));

    // Neither names one: not "every interface", but "no NMOS link".
    assert_eq!(Config::default().node_interface(), None);
}

/// A blank in the file is the same answer as no key at all — otherwise
/// saving the dropdown's first option would write down something that read
/// as an interface called "".
#[test]
fn an_empty_nmos_link_reads_as_unset_rather_than_as_an_interface() {
    let (config, warnings) =
        Config::from_toml("[network]\ninterface = \"en7\"\n[node]\ninterface = \"\"\n").unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(config.node.interface, None);
    assert_eq!(config.node_interface().as_deref(), Some("en7"));
}

/// Every machine runs LunaLux, so "LunaLux" names none of them: an
/// unnamed node is called by its host name (N-28), and by its address only
/// when the system will not say a host name.
#[test]
fn an_unnamed_node_is_called_by_its_host_name() {
    let config = Config::default();
    assert_eq!(config.node.port, DEFAULT_NODE_PORT);
    assert!(config.node.label.is_empty());
    let expected = host_name().unwrap_or_else(|| "10.9.9.5".to_string());
    assert_eq!(config.node_label("10.9.9.5"), expected);
    assert!(!config.node_label("10.9.9.5").contains("LunaLux"));
    if host_name().is_some() {
        assert_eq!(
            config.node_label("10.9.9.5"),
            config.host_label(),
            "the node and the words on a wall call this machine one name"
        );
    }
}

#[test]
fn a_node_label_of_only_spaces_is_no_label_at_all() {
    let mut config = Config::default();
    config.node.label = "   ".into();
    let expected = host_name().unwrap_or_else(|| "10.9.9.5".to_string());
    assert_eq!(config.node_label("10.9.9.5"), expected);
}

/// The default group is a decision, not an accident, so it is pinned here:
/// administratively scoped, mnemonic for ST 2110, and free of the `255`
/// octet that reads as broadcast at a glance (the owner's call, 2026-08-25
/// — see `DEFAULT_FIRST_GROUP`'s own docs for the reasoning).
#[test]
fn the_default_group_is_administratively_scoped_and_reads_as_multicast() {
    let config = Config::default();
    assert_eq!(
        config.send.groups.first_group,
        Ipv4Addr::new(239, 21, 10, 1)
    );
    assert_eq!(
        config.receive.groups.first_group,
        Ipv4Addr::new(239, 21, 10, 1)
    );
    assert!(DEFAULT_FIRST_GROUP.is_multicast());
    assert_eq!(
        DEFAULT_FIRST_GROUP.octets()[0],
        239,
        "the default has to stay inside 239/8, which does not route off-site"
    );
    assert!(
        !DEFAULT_FIRST_GROUP.octets().contains(&255),
        "an octet of 255 reads as broadcast to whoever glances at it"
    );
    assert_eq!(
        config.receive.groups.describe(),
        "239.21.10.1–239.21.10.254 port 5004"
    );
    assert!(
        !config.send.groups.last_group.octets().contains(&255),
        "nor does the pool's end"
    );
}

// ------------------------------------------------------------------ ranges

#[test]
fn a_range_walks_upwards_and_stops_at_its_end() {
    let range = MulticastRange {
        first_group: Ipv4Addr::new(239, 21, 0, 250),
        last_group: Ipv4Addr::new(239, 21, 1, 1),
        port: 5004,
    };
    assert_eq!(range.nth(0), Some(Ipv4Addr::new(239, 21, 0, 250)));
    assert_eq!(
        range.nth(7),
        Some(Ipv4Addr::new(239, 21, 1, 1)),
        "a range carries over into the next octet rather than stopping at .255"
    );
    assert_eq!(range.nth(8), None);
    assert_eq!(range.groups().count(), 8);
    assert!(range.contains(Ipv4Addr::new(239, 21, 1, 0)));
    assert!(!range.contains(Ipv4Addr::new(239, 21, 1, 2)));
    assert_eq!(
        range.socket(1),
        Some(SocketAddrV4::new(Ipv4Addr::new(239, 21, 0, 251), 5004))
    );
    assert_eq!(range.describe(), "239.21.0.250–239.21.1.1 port 5004");
}

// -------------------------------------------------------------- the file

#[test]
fn a_configuration_survives_a_trip_through_the_file() {
    let mut config = Config::default();
    config.network.interface = Some("eth2".into());
    config.device.address = "box.local".into();
    config.device.port = 80;
    config.registry.address = Some("10.9.9.1".into());
    config.registry.port = 8235;
    config.send.groups = MulticastRange {
        first_group: Ipv4Addr::new(239, 20, 20, 1),
        last_group: Ipv4Addr::new(239, 20, 20, 4),
        port: 6000,
    };
    config.send.reserved = parse_reserved_list("239.10.10.0/24, 239.30.1.1-239.30.1.9").unwrap();
    config.send.ttl = 8;
    config.receive.groups = MulticastRange {
        first_group: Ipv4Addr::new(239, 30, 30, 1),
        last_group: Ipv4Addr::new(239, 30, 30, 2),
        port: 5006,
    };
    config.node.port = 7999;
    config.node.label = "Rack 3 sender".into();
    config.bench.port = 9000;
    config.bench.results = PathBuf::from("/tmp/lunalux results/with spaces");
    // Every field here must be set to something *other* than its default,
    // or this test cannot see a field the writer forgot: a value that was
    // never written comes back as the default and compares equal.
    // `bench.logging` was added at its default and this test passed while
    // `to_toml` was silently omitting it, which would have cost an
    // operator their switch on the next restart (L-01).
    config.bench.logging = true;

    let (round_tripped, warnings) = Config::from_toml(&config.to_toml()).unwrap();
    assert_eq!(round_tripped, config);
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn the_written_file_explains_itself() {
    let text = Config::default().to_toml();
    assert!(text.contains("# LunaLux settings for this machine."));
    for table in [
        "[network]",
        "[device]",
        "[registry]",
        "[node]",
        "[send]",
        "[receive]",
        "[bench]",
    ] {
        assert!(text.contains(table), "the file has no {table} table");
    }
    assert!(
        text.contains("version = 1"),
        "a reader needs to know which shape this is"
    );
}

#[test]
fn a_missing_file_is_not_an_error_it_is_an_unconfigured_machine() {
    let path = temp_path("missing").with_file_name("not-there.toml");
    let loaded = Config::read(&path).unwrap();
    assert!(loaded.created);
    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warnings.is_empty());
}

#[test]
fn writing_then_reading_gives_the_same_settings_back() {
    let path = temp_path("round-trip");
    let mut config = Config::default();
    config.network.interface = Some("en7".into());
    config.node.interface = Some("en0".into());
    config.ptp.enabled = true;
    config.ptp.interface = Some("en6".into());
    config.ptp.domain = 42;
    config.device.address = "10.9.9.2".into();
    config.bench.results = PathBuf::from("/var/lunalux");
    config.write(&path).unwrap();

    let loaded = Config::read(&path).unwrap();
    assert!(!loaded.created);
    assert_eq!(loaded.config, config);
}

#[test]
fn settings_from_a_newer_lunalux_are_reported_not_fatal() {
    let text = "\
version = 1

[network]
interface = \"en7\"

[telemetry]
enabled = true
";
    let (config, warnings) = Config::from_toml(text).unwrap();
    assert_eq!(config.network.interface.as_deref(), Some("en7"));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("telemetry.enabled"), "{warnings:?}");
}

#[test]
fn an_unusable_setting_is_refused_by_name() {
    for (text, needle) in [
        ("[device]\nport = 0", "port 0 means"),
        ("[device]\nport = \"8090\"", "expected a whole number"),
        ("[network]\ninterface = 7", "expected text in quotes"),
        ("[send]\nfirst_group = \"nope\"", "is not an IPv4 address"),
        (
            "[send]\nfirst_group = \"10.0.0.1\"",
            "is not a multicast group",
        ),
        ("[receive]\nlast_group = \"nope\"", "is not an IPv4 address"),
        (
            "[send]\nreserved = \"10.0.0.1\"",
            "is not a multicast group",
        ),
        (
            "[send]\nreserved = \"239.1.1.9-239.1.1.1\"",
            "runs backwards",
        ),
        ("[send]\nttl = 900", "not a TTL"),
    ] {
        let error = Config::from_toml(text).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(needle),
            "{text:?} said {message:?}, expected it to mention {needle:?}"
        );
    }
}

#[test]
fn a_broken_file_says_which_line() {
    let path = temp_path("broken");
    std::fs::write(&path, "[network]\ninterface = \n").unwrap();
    let error = Config::read(&path).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("line 2"), "{message}");
    assert!(
        message.contains(&path.display().to_string()),
        "an error about a file must name the file: {message}"
    );
}

// -------------------------------------------------------------- validation

#[test]
fn an_interface_that_is_not_there_is_said_in_a_sentence() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    let problems = config.problems(&a_machine());
    let problem = problems
        .iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(problem.blocking);
    assert!(problem.message.contains("no interface called en5"));
    assert!(
        problem.message.contains("en7"),
        "it must say what the machine does have: {}",
        problem.message
    );
}

/// R-26's renumbering finding: a NIC that was `en5` all week comes back as
/// `en3` after a replug, with a self-assigned address and nothing an
/// operator edited. "No interface called en5" alone reads like a typo;
/// this checks the hint that separates the two.
#[test]
fn a_vanished_interface_points_at_the_one_nothing_claims() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    let machine = vec![
        iface("lo0", &[Ipv4Addr::LOCALHOST], true, true),
        // The renumbered adapter: not en5 any more, and not yet handed a
        // real address.
        iface("en3", &[], true, true),
        iface("en7", &[Ipv4Addr::new(10, 9, 9, 5)], true, true),
    ];
    let problem = config
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(
        problem.message.contains("en3 is not named by any setting"),
        "{}",
        problem.message
    );
    assert!(
        problem.message.contains("replug"),
        "the hint should explain what kind of thing this is: {}",
        problem.message
    );
    // en7 is claimed by nothing here either, but it has a real address, so
    // it is not a candidate for "this might be the renumbered adapter".
    assert!(!problem.message.contains("en7 is not named"));
}

/// The same hint, worded for self-assigned addresses: a NIC that has
/// picked itself a `169.254` address is exactly as unclaimed as one with
/// none, and the message should say which it found.
#[test]
fn a_self_assigned_address_reads_as_unclaimed_too() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    let machine = vec![
        iface("lo0", &[Ipv4Addr::LOCALHOST], true, true),
        iface("en3", &[Ipv4Addr::new(169, 254, 3, 9)], true, true),
    ];
    let problem = config
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(
        problem
            .message
            .contains("only has a self-assigned address (169.254.3.9)"),
        "{}",
        problem.message
    );
}

/// More than one unclaimed candidate is listed rather than guessed at —
/// naming one of two as *the* replacement would be a claim this code
/// cannot back up.
#[test]
fn more_than_one_unclaimed_candidate_is_listed_without_picking_one() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    let machine = vec![iface("en3", &[], true, true), iface("en8", &[], true, true)];
    let problem = config
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(problem.message.contains("en3, en8"), "{}", problem.message);
    assert!(
        problem.message.contains("one of them may be"),
        "with two candidates neither is singled out as *the* answer: {}",
        problem.message
    );
    assert!(
        !problem.message.contains("en3 is not named"),
        "the singular phrasing is for exactly one candidate: {}",
        problem.message
    );
}

/// A machine's virtual interfaces (`utun*`, `awdl0`, …) are addressless as
/// a matter of course and must never be offered up as "maybe this is your
/// renumbered NIC" — that would be the exact noise this hint exists to
/// avoid.
#[test]
fn virtual_interfaces_are_never_offered_as_a_renumbered_nic() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    let machine = vec![
        iface("utun3", &[], true, false),
        iface("awdl0", &[], true, true),
        iface("bridge0", &[], true, true),
    ];
    let problem = config
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(
        !problem.message.contains("not named by any setting"),
        "none of these should read as a candidate: {}",
        problem.message
    );
}

/// An interface already named by the *other* setting is not "unclaimed" —
/// it is doing something else, not sitting there waiting to be found.
#[test]
fn an_interface_already_claimed_by_the_other_setting_is_not_offered() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    config.node.interface = Some("en3".into());
    let machine = vec![iface("en3", &[], true, true)];
    let problem = config
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the missing interface is reported");
    assert!(
        !problem.message.contains("not named by any setting"),
        "en3 is named by node.interface, so it is not unclaimed: {}",
        problem.message
    );
}

#[test]
fn an_interface_that_is_unplugged_says_so_rather_than_failing_later() {
    let mut config = Config::default();
    config.network.interface = Some("en0".into());
    let problems = config.problems(&a_machine());
    let problem = problems
        .iter()
        .find(|p| p.setting == "network.interface")
        .expect("the unusable interface is reported");
    assert!(problem.blocking);
    assert!(
        problem.message.contains("switched off") || problem.message.contains("not connected"),
        "{}",
        problem.message
    );
}

/// ADR 0020: the control role is diagnosed on its own terms, never by
/// comparing it against the media one. A perfectly good media interface
/// does not excuse an NMOS link that is not on this machine — and the
/// message has to say what it costs, because a node that does not start is
/// the deliberate outcome.
#[test]
fn an_nmos_link_that_is_not_there_is_refused_on_its_own_terms() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en7".into());
    config.node.interface = Some("en5".into());
    let problems = config.problems(&a_machine());
    assert!(
        !problems.iter().any(|p| p.setting == "network.interface"),
        "the media interface is fine and must not be blamed: {problems:?}"
    );
    let problem = problems
        .iter()
        .find(|p| p.setting == "node.interface")
        .expect("the missing NMOS link is reported");
    assert!(problem.blocking);
    assert!(problem.message.contains("en5"), "{}", problem.message);
    assert!(
        problem.message.contains("would not start"),
        "the operator has to learn that the node does not come up: {}",
        problem.message
    );
}

/// The same NIC named for both roles must not be complained about twice —
/// one interface, one sentence.
#[test]
fn the_nmos_link_is_not_reported_twice_when_it_follows_the_media_network() {
    let mut config = Config::filled_from(&a_machine());
    config.network.interface = Some("en5".into());
    config.node.interface = None;
    let problems = config.problems(&a_machine());
    let named: Vec<&str> = problems
        .iter()
        .map(|p| p.setting.as_str())
        .filter(|setting| setting.ends_with(".interface"))
        .collect();
    assert_eq!(named, vec!["network.interface"], "{named:?}");
}

/// A machine set up for loopback still runs its node; it just runs it for
/// itself. Advisory, because that is a legitimate way to work and R-01
/// already ruled that a setting is not refused for the world being
/// temporarily wrong.
#[test]
fn an_nmos_link_on_loopback_is_said_out_loud_but_not_refused() {
    let mut config = Config::filled_from(&a_machine());
    config.node.interface = Some("lo0".into());
    let problem = config
        .problems(&a_machine())
        .into_iter()
        .find(|p| p.setting == "node.interface")
        .expect("a loopback NMOS link is reported");
    assert!(!problem.blocking, "{problem:?}");
    assert!(
        problem.message.contains("announced to nothing"),
        "{}",
        problem.message
    );
}

#[test]
fn an_interface_up_but_incapable_of_multicast_is_saved_and_said_out_loud() {
    let machine = vec![iface("lo", &[Ipv4Addr::LOCALHOST], true, false)];
    let mut config = Config::filled_from(&machine);
    config.network.interface = Some("lo".into());
    let problems = config.problems(&machine);
    let problem = problems
        .iter()
        .find(|p| p.setting == "network.interface")
        .expect("the incapable interface is reported");
    assert!(
        !problem.blocking,
        "an interface that exists is a device-shaped problem, not a typo: {problem:?}"
    );
    assert!(
        problem.message.contains("cannot carry multicast"),
        "{}",
        problem.message
    );
    assert!(
        !problem.message.contains("Plug it in"),
        "a loopback that structurally cannot do multicast is not fixed by plugging anything in: {}",
        problem.message
    );
}

#[test]
fn no_multicast_does_not_excuse_an_interface_that_is_also_unaddressed() {
    // The advisory arm must sit behind the blocking ones: an interface can
    // fail more than one way at once, and the mildest verdict must not win
    // just because it matched first.
    let machine = vec![iface("lo", &[], true, false)];
    let mut config = Config::filled_from(&machine);
    config.network.interface = Some("lo".into());
    let problems = config.problems(&machine);
    let problem = problems
        .iter()
        .find(|p| p.setting == "network.interface")
        .expect("the unaddressed interface is reported");
    assert!(
        problem.blocking,
        "no IPv4 address is blocking whether or not multicast is also missing: {problem:?}"
    );
}

/// R-28: `bridge0` always exists on macOS, addressed or not, so an
/// operator who names it in Settings with nothing plugged into Thunderbolt
/// gets a machine that looks configured and cannot work. Both roles that
/// can name an interface earn the same caveat when that is what happened.
#[test]
fn an_addressless_bridge0_earns_its_own_sentence() {
    let machine = vec![iface("bridge0", &[], true, true)];

    let mut network_only = Config::filled_from(&machine);
    network_only.network.interface = Some("bridge0".into());
    let problem = network_only
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "network.interface")
        .expect("the addressless interface is reported");
    assert!(problem.blocking, "{problem:?}");
    assert!(
        problem.message.contains("Thunderbolt Bridge"),
        "{}",
        problem.message
    );

    let mut node_link = Config::filled_from(&machine);
    node_link.node.interface = Some("bridge0".into());
    let problem = node_link
        .problems(&machine)
        .into_iter()
        .find(|p| p.setting == "node.interface")
        .expect("the addressless NMOS link is reported");
    assert!(problem.blocking, "{problem:?}");
    assert!(
        problem.message.contains("Thunderbolt Bridge"),
        "{}",
        problem.message
    );

    assert_eq!(bridge0_caveat("en5"), "", "only bridge0 earns the caveat");
}

#[test]
fn a_workable_machine_has_only_advice_left() {
    let mut config = Config::filled_from(&a_machine());
    config.device.address = "10.9.9.2".into();
    let problems = config.problems(&a_machine());
    assert!(
        problems.iter().all(|p| !p.blocking),
        "nothing should block on a machine that is set up: {problems:?}"
    );
}

#[test]
fn an_unnamed_device_is_advice_not_a_refusal() {
    let config = Config::filled_from(&a_machine());
    let problem = config
        .problems(&a_machine())
        .into_iter()
        .find(|p| p.setting == "device.address")
        .expect("an unnamed device is mentioned");
    assert!(
        !problem.blocking,
        "a bench with no device named yet must still be able to save its settings"
    );
}

#[test]
fn a_range_that_runs_off_the_end_of_multicast_is_refused() {
    let mut config = Config::default();
    config.send.groups = MulticastRange {
        first_group: Ipv4Addr::new(239, 255, 255, 250),
        last_group: Ipv4Addr::new(240, 0, 0, 25),
        port: 5004,
    };
    let problems = config.problems(&a_machine());
    assert!(
        problems
            .iter()
            .any(|p| p.setting == "send.last_group" && p.blocking),
        "{problems:?}"
    );
    config.send.groups.last_group = Ipv4Addr::new(239, 255, 255, 1);
    assert!(
        config
            .problems(&a_machine())
            .iter()
            .any(|p| p.setting == "send.last_group" && p.message.contains("backwards")),
        "a range that runs backwards is refused too"
    );
}

/// ADR 0037: `[send]` is the site's pool. A file from before N-29 still
/// loads — its `group_count`, the machine's old block, is read past
/// quietly and is not the pool's width — and is never written again.
#[test]
fn a_file_from_before_n29_loads_and_its_block_becomes_the_pool() {
    let old = "[send]\nfirst_group = \"239.21.12.1\"\ngroup_count = 16\nport = 5021\n\
               [receive]\nfirst_group = \"239.21.12.1\"\ngroup_count = 16\nport = 5041\n";
    let (config, warnings) = Config::from_toml(old).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        config.send.groups.first_group,
        Ipv4Addr::new(239, 21, 12, 1)
    );
    assert_eq!(
        config.send.groups.last_group,
        Ipv4Addr::new(239, 21, 12, 254)
    );
    assert_eq!(config.send.groups.port, 5021);
    assert_eq!(
        config.send.groups.describe(),
        "239.21.12.1–239.21.12.254 port 5021"
    );
    let written = config.to_toml();
    assert!(!written.contains("group_count"), "{written}");
    assert!(
        written.contains("last_group = \"239.21.12.254\""),
        "{written}"
    );
}

#[test]
fn reserved_groups_are_one_group_a_range_or_a_block() {
    let spans =
        parse_reserved_list(" 239.10.10.7, 239.10.10.20-239.10.10.40 ,239.255.0.0/16,").unwrap();
    assert_eq!(spans.len(), 3);
    assert!(spans[0].contains(Ipv4Addr::new(239, 10, 10, 7)));
    assert!(!spans[0].contains(Ipv4Addr::new(239, 10, 10, 8)));
    assert!(spans[1].contains(Ipv4Addr::new(239, 10, 10, 33)));
    assert_eq!(spans[2].first, Ipv4Addr::new(239, 255, 0, 0));
    assert_eq!(spans[2].last, Ipv4Addr::new(239, 255, 255, 255));
    assert_eq!(spans[1].to_string(), "239.10.10.20-239.10.10.40");
    assert_eq!(parse_reserved_list("").unwrap(), Vec::new());
    for (typed, says) in [
        ("239.1.1", "not an address"),
        ("10.0.0.0/8", "not a multicast group"),
        ("239.1.1.0/40", "a block is written like"),
    ] {
        let why = parse_reserved_list(typed).unwrap_err();
        assert!(why.contains(says), "{typed}: {why}");
    }
    let send = SendSettings {
        reserved: parse_reserved_list("239.10.10.0/24").unwrap(),
        ..SendSettings::default()
    };
    assert!(send.reserved_span(Ipv4Addr::new(239, 10, 10, 3)).is_some());
    assert_eq!(send.reserved_setting(), "239.10.10.0-239.10.10.255");
}

// ------------------------------------------------------------ viewer slots

/// A machine nobody has configured is still somewhere video can be sent:
/// two destinations, named plainly, out of the box (M6-08).
#[test]
fn a_fresh_install_offers_two_named_slots() {
    let config = Config::default();
    assert_eq!(config.viewer_slots(), ["Viewer 1", "Viewer 2"]);
    assert!(
        !config
            .problems(&[])
            .iter()
            .any(|p| p.setting == "viewer.slots"),
        "the default shape of this machine is not something to complain about"
    );
}

/// The owner's own example, read back from the file the way an operator
/// would have typed it: four slots for a quad split, named for where they
/// are on screen.
#[test]
fn the_slots_are_whatever_the_operator_named_in_whatever_order() {
    let (config, warnings) = Config::from_toml(
        "[viewer]\n\
         slots = \"MultiviewTopLeft, MultiviewTopRight, MultiviewBottomLeft, \
         MultiviewBottomRight\"\n",
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        config.viewer_slots(),
        [
            "MultiviewTopLeft",
            "MultiviewTopRight",
            "MultiviewBottomLeft",
            "MultiviewBottomRight"
        ],
        "the order written is the order shown"
    );
}

/// A send-only machine offering nothing is a real answer, not a syntax
/// error — but it is worth telling the operator, because "nothing can
/// route to me" is otherwise discovered from the other end.
#[test]
fn a_machine_may_declare_no_slots_at_all_and_is_told_what_that_means() {
    let (config, _) = Config::from_toml("[viewer]\nslots = \"\"\n").unwrap();
    assert!(config.viewer_slots().is_empty());
    let problem = config
        .problems(&[])
        .into_iter()
        .find(|p| p.setting == "viewer.slots")
        .expect("a machine nothing can route to should say so");
    assert!(!problem.blocking, "it is a choice, not a fault");
    assert!(problem.message.contains("route video to it"), "{problem:?}");
}

#[test]
fn a_slot_list_that_could_not_work_is_refused_by_sentence() {
    for (typed, needle) in [
        ("Left,,Right", "has no name"),
        ("Left, Left", "more than one slot called"),
        ("a = b", "identity across restarts"),
        ("no#hash", "identity across restarts"),
    ] {
        let error = parse_slot_list(typed).unwrap_err();
        assert!(
            error.contains(needle),
            "{typed:?} said {error:?}, expected it to mention {needle:?}"
        );
    }
    let too_many: Vec<String> = (0..=MAX_VIEWER_SLOTS)
        .map(|n| format!("Slot {n}"))
        .collect();
    let error = parse_slot_list(&too_many.join(",")).unwrap_err();
    assert!(error.contains("the most is 16"), "{error}");

    // And the file refuses it the same way, naming the setting.
    let error = Config::from_toml("[viewer]\nslots = \"Left, Left\"\n").unwrap_err();
    assert!(error.to_string().contains("viewer.slots"), "{error}");
}

/// Slot names are half a line in the node's identity file, so whatever
/// survives this parser has to survive that file — the two checks are one
/// rule stated in two crates, and this is the one an operator meets first.
#[test]
fn slot_names_are_trimmed_so_a_stray_space_is_not_a_different_slot() {
    assert_eq!(
        parse_slot_list("  Left ,Right  ").unwrap(),
        ["Left", "Right"]
    );
    assert!(parse_slot_list("   ").unwrap().is_empty());
}

#[test]
fn the_slot_list_survives_being_written_and_read_back() {
    let mut config = Config::default();
    config.viewer.slots = vec!["Confidence".into(), "Program".into()];
    let (again, warnings) = Config::from_toml(&config.to_toml()).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(again.viewer_slots(), ["Confidence", "Program"]);
}

// ------------------------------------------------------------- sender rows

/// A machine nobody has configured offers exactly what G-02 compiled in,
/// under exactly the names G-02 used: the point of ADR 0024's default is
/// that an existing install upgrades and notices nothing.
#[test]
fn a_fresh_install_offers_the_two_rows_it_always_had() {
    let config = Config::default();
    assert_eq!(config.sender_rows(), ["Pattern 1", "Pattern 2"]);
    assert!(
        !config
            .problems(&[])
            .iter()
            .any(|p| p.setting == "sender.rows"),
        "the default shape of this machine is not something to complain about"
    );
}

/// The owner's ask, read back from the file the way they would have typed
/// it: "configuring multiple test patterns from a generator" is four rows
/// named for what is on them.
#[test]
fn the_rows_are_whatever_the_operator_named_in_whatever_order() {
    let (config, warnings) = Config::from_toml(
        "[sender]\n\
         rows = \"Bars, Slate, Grid, Sync test\"\n",
    )
    .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        config.sender_rows(),
        ["Bars", "Slate", "Grid", "Sync test"],
        "the order written is the order shown, and the order groups are taken in"
    );
}

/// A receive-only machine offering nothing is a real answer, not a syntax
/// error — the mirror of the same rule for slots, and worth saying for the
/// same reason.
#[test]
fn a_machine_may_declare_no_rows_at_all_and_is_told_what_that_means() {
    let (config, _) = Config::from_toml("[sender]\nrows = \"\"\n").unwrap();
    assert!(config.sender_rows().is_empty());
    let problem = config
        .problems(&[])
        .into_iter()
        .find(|p| p.setting == "sender.rows")
        .expect("a machine nothing can route from should say so");
    assert!(!problem.blocking, "it is a choice, not a fault");
    assert!(
        problem.message.contains("route video from it"),
        "{problem:?}"
    );
}

/// The same four refusals as a slot list, in the operator's own noun: a
/// person naming rows must not be told about slots.
#[test]
fn a_row_list_that_could_not_work_is_refused_by_sentence() {
    for (typed, needle) in [
        ("Bars,,Grid", "Row 2 has no name"),
        ("Bars, Bars", "more than one row called"),
        ("a = b", "identity across restarts"),
        ("no#hash", "identity across restarts"),
    ] {
        let error = parse_row_list(typed).unwrap_err();
        assert!(
            error.contains(needle),
            "{typed:?} said {error:?}, expected it to mention {needle:?}"
        );
        assert!(
            !error.contains("slot"),
            "a row refusal must not talk about slots: {error:?}"
        );
    }
    let too_many: Vec<String> = (0..=MAX_SENDER_ROWS).map(|n| format!("Row {n}")).collect();
    let error = parse_row_list(&too_many.join(",")).unwrap_err();
    assert!(error.contains("the most is 16"), "{error}");

    // And the file refuses it the same way, naming the setting.
    let error = Config::from_toml("[sender]\nrows = \"Bars, Bars\"\n").unwrap_err();
    assert!(error.to_string().contains("sender.rows"), "{error}");
}

/// Row names are half a line in the node's identity file, exactly as slot
/// names are, so the two lists trim identically.
#[test]
fn row_names_are_trimmed_so_a_stray_space_is_not_a_different_row() {
    assert_eq!(parse_row_list("  Bars ,Grid  ").unwrap(), ["Bars", "Grid"]);
    assert!(parse_row_list("   ").unwrap().is_empty());
}

#[test]
fn the_row_list_survives_being_written_and_read_back() {
    let mut config = Config::default();
    config.sender.rows = vec!["Slate".into(), "Bars".into(), "Grid".into()];
    let (again, warnings) = Config::from_toml(&config.to_toml()).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(again.sender_rows(), ["Slate", "Bars", "Grid"]);
}

/// ADR 0024 chose `[sender] rows` to be *exactly* `[viewer] slots` so that
/// an operator who has learned one has learned the other. That is a
/// property worth a test, because the two parsers share a mechanism and
/// could drift apart in what they accept while both still passing their
/// own tests.
#[test]
fn the_two_name_lists_accept_and_refuse_exactly_the_same_strings() {
    for typed in [
        "",
        "   ",
        "One",
        "  One , Two  ",
        "One,,Two",
        "One, One",
        "a = b",
        "no#hash",
        "SDI 3/Ancillary, Confidence",
    ] {
        assert_eq!(
            parse_slot_list(typed).is_ok(),
            parse_row_list(typed).is_ok(),
            "the two lists disagree about {typed:?}"
        );
        if let (Ok(slots), Ok(rows)) = (parse_slot_list(typed), parse_row_list(typed)) {
            assert_eq!(slots, rows, "the two lists read {typed:?} differently");
        }
    }
}

/// PTP's three settings survive the file, including the two that are
/// easy to lose: a domain that is not the default, and an interface
/// that is not the media one (ADR 0030 §5 — the PTP link may differ).
#[test]
fn the_clocks_settings_survive_the_file() {
    let text = "\
version = 1

[network]
interface = \"en7\"

[ptp]
enabled = true
interface = \"en6\"
domain = 0
";
    let (config, warnings) = Config::from_toml(text).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(config.ptp.enabled);
    assert_eq!(config.ptp.interface.as_deref(), Some("en6"));
    assert_eq!(
        config.ptp.domain, 0,
        "domain 0 is a real domain, not absent"
    );
    assert_eq!(config.ptp_interface(None).as_deref(), Some("en6"));
}

/// An empty PTP interface means *the media network*, which is the usual
/// answer — never an interface called "".
#[test]
fn an_unset_ptp_interface_follows_the_media_network() {
    let text = "\
version = 1

[network]
interface = \"en7\"

[ptp]
enabled = true
interface = \"\"
";
    let (config, _) = Config::from_toml(text).unwrap();
    assert_eq!(config.ptp.interface, None);
    assert_eq!(config.ptp_interface(None).as_deref(), Some("en7"));
    // …and a flag still wins over both, like every other resolver here.
    assert_eq!(config.ptp_interface(Some("en9")).as_deref(), Some("en9"));
}

/// PTP is off on a machine nobody has configured: a fresh install
/// presents no PTP port to anybody's network.
#[test]
fn a_fresh_install_follows_no_clock() {
    let config = Config::default();
    assert!(!config.ptp.enabled);
    assert_eq!(config.ptp.interface, None);
    assert_eq!(config.ptp.domain, 127);
    // And with PTP off, a missing interface is not a problem anybody has.
    assert!(
        !config
            .problems(&[])
            .iter()
            .any(|p| p.setting == "ptp.interface"),
        "an unconfigured machine should not be nagged about a clock it does not use"
    );
}

/// A domain outside 0..=127 is not a domain — better refused at the file
/// than silently truncated into somebody else's clock.
#[test]
fn a_domain_outside_the_range_is_refused() {
    let text = "\
version = 1

[ptp]
domain = 200
";
    let error = Config::from_toml(text).unwrap_err().to_string();
    assert!(error.contains("ptp.domain"), "{error}");
    assert!(error.contains("0 to 127"), "{error}");
}

/// PTP on with nowhere to listen is a blocking problem with a sentence,
/// not a follower that quietly never locks.
#[test]
fn ptp_on_with_no_interface_anywhere_is_blocking() {
    let mut config = Config::default();
    config.ptp.enabled = true;
    let problem = config
        .problems(&[])
        .into_iter()
        .find(|p| p.setting == "ptp.interface")
        .expect("a problem about the clock's interface");
    assert!(problem.blocking);
    assert!(problem.message.contains("PTP is on"), "{}", problem.message);
}

// ------------------------------------------------------------- MV-09 hosts

#[test]
fn a_streams_name_carries_the_machine_the_operator_named() {
    let mut config = Config::default();
    config.node.label = "Rack 3 Mac".into();
    assert_eq!(config.host_label(), "Rack 3 Mac");
    assert_eq!(config.stream_name("Pattern 1"), "Rack 3 Mac · Pattern 1");
}

#[test]
fn an_unnamed_machine_is_called_by_its_host_name() {
    let config = Config::default();
    let label = config.host_label();
    assert!(!label.is_empty());
    assert!(!label.contains('.'), "no domain: {label}");
    assert_eq!(
        config.stream_name("Pattern 1"),
        format!("{label} · Pattern 1")
    );
}

#[test]
fn a_host_name_loses_its_domain_and_an_address_is_not_a_name() {
    assert_eq!(
        super::short_host("prawnstar.localdomain").as_deref(),
        Some("prawnstar")
    );
    assert_eq!(
        super::short_host("lab-brat.local").as_deref(),
        Some("lab-brat")
    );
    assert_eq!(super::short_host("the-brain").as_deref(), Some("the-brain"));
    assert_eq!(super::short_host("10.0.0.5"), None);
    assert_eq!(super::short_host("localhost"), None);
    assert_eq!(super::short_host("  "), None);
}

/// R-45: only a binary in a Cargo build tree is a development build.
#[test]
fn a_build_tree_is_target_debug_or_release_and_nothing_else() {
    for dev in [
        "/Users/me/Desktop/Project 2110/lunalux-engine/target/debug/lunalux-multiview",
        "/Users/me/src/lunalux-engine/target/release/lunalux-bench",
        "/Users/me/src/lunalux-engine/target/debug/deps/lunalux_config-0123abcd",
        "/home/me/lunalux-engine/target/aarch64-apple-darwin/release/lunalux-pattern",
    ] {
        assert!(super::in_build_tree(Path::new(dev)), "{dev}");
    }
    for installed in [
        "/Users/me/Applications/LunaLux/LunaLux Multiview.app/Contents/MacOS/lunalux-multiview",
        "/Users/me/Applications/LunaLux/bin/lunalux-bench",
        "/Applications/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app",
        "/home/me/.local/bin/lunalux-bench",
        "/usr/bin/lunalux-multiview",
        // A folder merely called `release` is not a build tree.
        "/Users/me/Downloads/release/bin/lunalux-bench",
    ] {
        assert!(!super::in_build_tree(Path::new(installed)), "{installed}");
    }
}

#[test]
fn a_repositorys_evidence_folder_is_recognised_by_its_last_two_names() {
    assert!(super::is_repository_results(Path::new(
        "/Users/me/Desktop/Project 2110/lunalux-engine/fixtures/validation"
    )));
    assert!(super::is_repository_results(Path::new(
        "/Users/me/Desktop/Project 2110/lunalux-engine/fixtures/validation/"
    )));
    assert!(!super::is_repository_results(Path::new(
        "/Users/me/Library/Application Support/LunaLux/results"
    )));
    assert!(!super::is_repository_results(Path::new(
        "/Volumes/Evidence/validation"
    )));
}

/// A test binary is a development build, so a stored repository folder is
/// used as it is — the development half of R-45's rule, which is what
/// keeps bench scripts' runs landing where analysis sessions look.
#[test]
fn a_development_build_keeps_a_stored_repository_folder() {
    let mut config = Config::default();
    let repo = PathBuf::from("/Users/me/src/lunalux-engine/fixtures/validation");
    config.bench.results = repo.clone();
    assert!(super::running_from_build_tree());
    assert_eq!(config.results_dir(None), repo);
    // Any other stored folder is used by everyone.
    config.bench.results = PathBuf::from("/Volumes/Evidence");
    assert_eq!(config.results_dir(None), PathBuf::from("/Volumes/Evidence"));
}

/// N-12: the site token round-trips, trimmed, and its absence is empty —
/// no other machine may reach this one.
#[test]
fn the_site_token_round_trips_and_defaults_to_none() {
    assert_eq!(Config::default().bench.site_token, "");
    let (config, warnings) =
        Config::from_toml("[bench]\nsite_token = \"  studio-b-7f3a  \"\n").expect("it reads");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(config.bench.site_token, "studio-b-7f3a");
    let (again, _) = Config::from_toml(&config.to_toml()).expect("it reads back");
    assert_eq!(again.bench.site_token, "studio-b-7f3a");
}
