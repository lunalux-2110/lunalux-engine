//! The Settings panel: this machine's configuration, as the browser sees
//! it and as the browser sends it back.
//!
//! R-01's requirement is that a second machine needs no text editor —
//! "LunaLux works after editing settings **in the browser only**" — so
//! everything in `lunalux-config` has to survive a round trip through
//! JSON, and everything wrong with what was typed has to come back as a
//! sentence rather than as a mysterious failure an hour later.
//!
//! Two kinds of wrong are treated differently on purpose:
//!
//! - **A nonexistent interface refuses the save.** It is a typo, and
//!   saving it would break the tool with no clue as to why.
//! - **An unreachable device is saved, and said out loud.** The box may
//!   simply be switched off, and an operator setting up a bench before
//!   plugging it in must still be able to write down its address.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lunalux_config::{Config, MulticastRange, Problem};
use lunalux_net::Interface;
use serde_json::{json, Value};

/// How long to wait for the device's control port before calling it
/// unreachable. Long enough for a switch to forward on a quiet network,
/// short enough that a Save with the box switched off still feels like a
/// button press rather than a hang.
pub const REACH_TIMEOUT: Duration = Duration::from_millis(1200);

/// The whole panel: what is set, what this machine has, and what is wrong
/// with the combination.
pub fn describe(
    config: &Config,
    path: &Path,
    interfaces: &[Interface],
    warnings: &[String],
) -> Value {
    let raw_problems = config.problems(interfaces);
    // R-28: a blocking problem on either interface setting already says
    // *why* nothing is reachable — no such interface, or one with no
    // address — and says it accurately. LOOPBACK_NOT_ADVERTISED below
    // claims "everything on this machine still works", which is only true
    // when the reason this machine is unreachable is a genuine, working
    // choice of loopback, not when the NMOS link cannot carry anything at
    // all. Without this check both messages showed together and
    // contradicted each other.
    let interface_already_blocking = raw_problems.iter().any(|p| {
        p.blocking && matches!(p.setting.as_str(), "node.interface" | "network.interface")
    });
    let mut problems: Vec<Value> = raw_problems.iter().map(problem_json).collect();
    // M6-04: a node whose address is loopback is deliberately not announced
    // to the network, and an operator has to be told that here rather than
    // discovering it as "the other Mac cannot see me".
    if !interface_already_blocking
        && !crate::advertise::is_reachable_from_the_network(&node_host(config, interfaces))
    {
        problems.push(json!({
            // Keyed to the NMOS link since R-30: which network this
            // machine's node is on is that setting's answer, and the media
            // interface may be perfectly good while this is not.
            "setting": "node.interface",
            "message": crate::advertise::LOOPBACK_NOT_ADVERTISED,
            "blocking": false,
        }));
    }
    // R-26: two interfaces on the same subnet is a configuration the OS
    // resolves by guessing which one traffic leaves by — not a bug, but a
    // foot-gun this project's own bench hit. Named here rather than
    // treated as a fault of either setting, since neither interface did
    // anything wrong on its own.
    if let Some(note) = same_subnet_note(interfaces) {
        problems.push(json!({
            "setting": "network.interface",
            "message": note,
            "blocking": false,
        }));
    }
    json!({
        "path": path.display().to_string(),
        "interfaces": interfaces.iter().map(describe_interface).collect::<Vec<_>>(),
        "settings": settings_json(config),
        "problems": problems,
        "warnings": warnings,
    })
}

/// The address this machine's node would reach the network by — the same
/// answer `main` gives the node itself, worked out from the interface list
/// already in hand rather than by asking the kernel a second time.
///
/// The **NMOS link's** address since R-30, not the media interface's: that
/// is what the node binds, publishes as its `href` and is advertised as
/// (ADR 0020 §4). The two are the same address on a single-NIC machine.
fn node_host(config: &Config, interfaces: &[Interface]) -> String {
    config
        .node_interface()
        .and_then(|name| {
            interfaces
                .iter()
                .find(|interface| interface.name == name)
                .and_then(|interface| interface.primary_ipv4())
        })
        .map(|address| address.to_string())
        .unwrap_or_default()
}

/// Two interfaces whose primary address sits on the same network prefix —
/// the bridge at `10.0.0.104` and the media NIC at `10.0.0.100`, both
/// `/24`, is the shape this project's own bench hit. Not a fault of
/// either setting: the OS resolves the ambiguity by guessing which
/// interface a packet leaves by, and that guess is what this names.
///
/// Only the primary address of each interface is checked, matching every
/// other "which address is this interface" question in this codebase
/// ([`Interface::primary_ipv4`]) — an interface with a second address on
/// a colliding subnet is a narrower case this does not chase.
fn same_subnet_note(interfaces: &[Interface]) -> Option<String> {
    let addressed: Vec<&Interface> = interfaces
        .iter()
        .filter(|i| !i.flags.is_loopback && i.primary_network().is_some())
        .collect();
    for (index, a) in addressed.iter().enumerate() {
        for b in &addressed[index + 1..] {
            let (a_network, a_mask) = a.primary_network().unwrap();
            let (b_network, b_mask) = b.primary_network().unwrap();
            if a_network == b_network && a_mask == b_mask {
                return Some(format!(
                    "{} and {} are both on {}/{}; video may leave by either.",
                    a.name,
                    b.name,
                    a_network,
                    prefix_length(a_mask)
                ));
            }
        }
    }
    None
}

/// `255.255.255.0` reads as `/24` — the shorthand a sentence naming a
/// subnet should use, not the four octets a person has to do the
/// arithmetic on themselves.
fn prefix_length(mask: std::net::Ipv4Addr) -> u32 {
    u32::from(mask).count_ones()
}

/// One NIC as the picker shows it: never a bare name, because "which of
/// these is the media network" is exactly the question an operator is
/// trying to answer.
///
/// The sentence itself is `lunalux-net`'s, not Bench's (N-02): the OBS
/// plugin's properties panel asks the same question of the same machine,
/// through the C ABI, and the two must not answer it differently.
fn describe_interface(interface: &Interface) -> Value {
    json!({
        "name": interface.name,
        "usable": interface.is_usable_for_media(),
        "note": interface.picker_note(),
    })
}

fn problem_json(problem: &Problem) -> Value {
    json!({
        "setting": problem.setting,
        "message": problem.message,
        "blocking": problem.blocking,
    })
}

fn settings_json(config: &Config) -> Value {
    json!({
        "interface": config.network.interface.clone().unwrap_or_default(),
        "device": {
            "address": config.device.address,
            "port": config.device.port,
        },
        "registry": {
            "address": config.registry.address.clone().unwrap_or_default(),
            "port": config.registry.port,
            // Hosting one is a different question from finding one
            // (ADR 0023), and the panel asks both in the same place
            // because an operator thinking about registries is thinking
            // about both at once.
            "serve": config.registry.serve,
            "serve_port": config.registry.serve_port,
        },
        // What this machine looks like to everything else on the network
        // (M6-03). The label is shown as the page's placeholder when it is
        // empty, which is why the generated name is sent alongside it.
        "node": {
            "port": config.node.port,
            "label": config.node.label,
            "default_label": config.node_label(&node_address(config)),
            // The NMOS link (ADR 0020). `interface` is what is stored —
            // empty meaning "same as the media network" — and
            // `follows_media` is the name that choice currently resolves
            // to, so the dropdown's first option can *show* it rather than
            // leaving a blank that reads as "nothing is happening". Empty
            // in `follows_media` means no media interface is chosen
            // either, which is the one state in which this machine's node
            // does not come up at all.
            "interface": config.node.interface.clone().unwrap_or_default(),
            "follows_media": config.interface(None).unwrap_or_default(),
        },
        // This machine's clock (ADR 0030). A separately switchable
        // subsystem like the registry above, and sent the same way: what
        // is stored, plus what an empty interface currently resolves to,
        // so the dropdown's "Same as the media network" can *show* the
        // name rather than leaving a blank. The page that renders it is
        // PTP-04; what it renders is here.
        "ptp": {
            "enabled": config.ptp.enabled,
            "interface": config.ptp.interface.clone().unwrap_or_default(),
            "follows_media": config.interface(None).unwrap_or_default(),
            "domain": config.ptp.domain,
        },
        // The sources this machine offers (ADR 0024): the one
        // comma-separated line the file holds, plus the qualified labels the
        // rest of the network will see — a reshape's effect is on other
        // people's screens, so the panel shows what those screens will say.
        // (No destinations: V-06 moved viewer windows into LunaLux Viewer,
        // and `[viewer] slots` is only read once, to move them there.)
        "sender": {
            "rows": config.sender.to_setting(),
            "labels": config
                .sender_rows()
                .iter()
                .map(|name| {
                    crate::pattern_sender::label_for(
                        &config.node_label(&node_address(config)),
                        name,
                    )
                })
                .collect::<Vec<_>>(),
        },
        "send": send_json(config),
        "receive": range_json(&config.receive.groups, None),
        "streams": {
            "directory": config.streams.directory.display().to_string(),
        },
        "bench": {
            "port": config.bench.port,
            "results": config.bench.results.display().to_string(),
        },
    })
}

/// The address the generated node name carries: the NMOS link's, exactly
/// as `crate::node::host` resolves it, and `localhost` when there is no
/// usable link. The panel only needs it to show a placeholder — the node
/// itself takes its name at startup and does not follow a later save
/// (`interfaces/configuration.md`).
fn node_address(config: &Config) -> String {
    crate::node::host(config)
}

/// `[send]` for the panel: the site's pool, the reserved groups and the
/// TTL (ADR 0037).
fn send_json(config: &Config) -> Value {
    let mut send = range_json(&config.send.groups, Some(config.send.ttl));
    send["reserved"] = json!(config.send.reserved_setting());
    send
}

fn range_json(range: &MulticastRange, ttl: Option<u32>) -> Value {
    let mut value = json!({
        "first_group": range.first_group.to_string(),
        "last_group": range.last_group.to_string(),
        "port": range.port,
        "describes": range.describe(),
    });
    if let Some(ttl) = ttl {
        value["ttl"] = json!(ttl);
    }
    value
}

/// Reads back what the page sent.
///
/// Every field is optional and falls back to `current`, so the panel can
/// send one changed setting without having to resend the rest, and so a
/// page from an older LunaLux cannot blank a setting it did not know to
/// send. Anything present but unusable comes back as one sentence naming
/// the field.
pub fn parse(body: &Value, current: &Config) -> Result<Config, String> {
    let mut config = current.clone();

    if let Some(name) = string_field(body, "interface")? {
        config.network.interface = Some(name).filter(|n| !n.is_empty());
    }
    if let Some(device) = body.get("device") {
        if let Some(address) = string_field(device, "address")? {
            config.device.address = address;
        }
        if let Some(port) = port_field(device, "device port")? {
            config.device.port = port;
        }
    }
    if let Some(registry) = body.get("registry") {
        if let Some(address) = string_field(registry, "address")? {
            config.registry.address = Some(address).filter(|a| !a.is_empty());
        }
        if let Some(port) = port_field(registry, "registry port")? {
            config.registry.port = port;
        }
        if let Some(serve) = bool_field(registry, "serve")? {
            config.registry.serve = serve;
        }
        if let Some(port) = named_port_field(registry, "serve_port", "registry hosting port")? {
            config.registry.serve_port = port;
        }
    }
    if let Some(node) = body.get("node") {
        if let Some(port) = port_field(node, "node port")? {
            config.node.port = port;
        }
        if let Some(label) = string_field(node, "label")? {
            config.node.label = label;
        }
        // The NMOS link. An empty box is the dropdown's first option,
        // "Same as the media network", and it is stored as nothing at all
        // — never as an interface called "" and never as "all of them"
        // (ADR 0020 §3).
        if let Some(name) = string_field(node, "interface")? {
            config.node.interface = Some(name).filter(|n| !n.is_empty());
        }
    }
    if let Some(ptp) = body.get("ptp") {
        if let Some(on) = bool_field(ptp, "enabled")? {
            config.ptp.enabled = on;
        }
        // The PTP link. An empty box is "Same as the media network", and
        // it is stored as nothing at all — never as an interface called
        // "" (the same rule the NMOS link follows, ADR 0020 §3).
        if let Some(name) = string_field(ptp, "interface")? {
            config.ptp.interface = Some(name).filter(|n| !n.is_empty());
        }
        if let Some(domain) = number_field(ptp, "domain", "PTP domain")? {
            config.ptp.domain =
                u8::try_from(domain)
                    .ok()
                    .filter(|d| *d <= 127)
                    .ok_or_else(|| {
                        format!("{domain} is not a PTP domain — those run from 0 to 127.")
                    })?;
        }
    }
    if let Some(sender) = body.get("sender") {
        if let Some(rows) = string_field(sender, "rows")? {
            // One parser for the file and the panel: a list the panel
            // accepts and the file refuses (or the reverse) would be a
            // machine that cannot reopen its own settings.
            config.sender.rows = lunalux_config::parse_row_list(&rows)?;
        }
    }
    if let Some(send) = body.get("send") {
        read_range(send, "send", &mut config.send.groups)?;
        // ADR 0037: groups the site keeps for senders that do not announce
        // themselves. One parser for file and panel.
        if let Some(reserved) = string_field(send, "reserved")? {
            config.send.reserved = lunalux_config::parse_reserved_list(&reserved)?;
        }
        if let Some(ttl) = number_field(send, "ttl", "send TTL")? {
            if !(1..=255).contains(&ttl) {
                return Err("The send TTL has to be between 1 and 255.".to_string());
            }
            config.send.ttl = ttl as u32;
        }
    }
    if let Some(receive) = body.get("receive") {
        read_range(receive, "receive", &mut config.receive.groups)?;
    }
    if let Some(streams) = body.get("streams") {
        if let Some(directory) = string_field(streams, "directory")? {
            if directory.is_empty() {
                return Err("Saved streams have to go somewhere — name a folder.".to_string());
            }
            config.streams.directory = PathBuf::from(directory);
        }
    }
    if let Some(bench) = body.get("bench") {
        if let Some(port) = port_field(bench, "page port")? {
            config.bench.port = port;
        }
        if let Some(results) = string_field(bench, "results")? {
            if results.is_empty() {
                return Err("Results have to go somewhere — name a folder.".to_string());
            }
            config.bench.results = PathBuf::from(results);
        }
    }
    Ok(config)
}

fn read_range(body: &Value, what: &str, range: &mut MulticastRange) -> Result<(), String> {
    if let Some(group) = string_field(body, "first_group")? {
        let parsed = group
            .parse()
            .map_err(|_| format!("The first {what} group, \"{group}\", is not an IPv4 address."))?;
        if parsed != range.first_group {
            range.first_group = parsed;
            range.last_group = lunalux_config::default_last_group(parsed);
        }
    }
    if let Some(group) = string_field(body, "last_group")? {
        range.last_group = group
            .parse()
            .map_err(|_| format!("The last {what} group, \"{group}\", is not an IPv4 address."))?;
    }
    if let Some(port) = port_field(body, &format!("{what} port"))? {
        range.port = port;
    }
    Ok(())
}

/// A string field, trimmed. `None` when the page did not send it at all;
/// `Some("")` when it sent an empty box, which is how a setting is
/// cleared.
fn string_field(body: &Value, key: &str) -> Result<Option<String>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_string())),
        Some(_) => Err(format!("The {key} field should be text.")),
    }
}

/// A number field. The page's `<input type=number>` sends a JSON number,
/// but an empty box sends `""` — treated as "not given" rather than as an
/// error, so clearing a box and saving keeps the old value instead of
/// refusing the whole form.
fn number_field(body: &Value, key: &str, what: &str) -> Result<Option<i64>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("The {what} should be a whole number, not \"{text}\".")),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("The {what} should be a whole number.")),
        Some(_) => Err(format!("The {what} should be a whole number.")),
    }
}

fn port_field(body: &Value, what: &str) -> Result<Option<u16>, String> {
    named_port_field(body, "port", what)
}

/// The same, for a section with more than one port in it.
fn named_port_field(body: &Value, key: &str, what: &str) -> Result<Option<u16>, String> {
    let Some(value) = number_field(body, key, what)? else {
        return Ok(None);
    };
    u16::try_from(value)
        .ok()
        .filter(|port| *port != 0)
        .map(Some)
        .ok_or_else(|| format!("The {what} has to be between 1 and 65535, not {value}."))
}

/// A switch. The page's `<input type=checkbox>` sends a JSON boolean;
/// anything else is a page and a server that disagree about a field, which
/// is worth saying rather than reading as "off".
fn bool_field(body: &Value, key: &str) -> Result<Option<bool>, String> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(format!("The {key} field should be a switch.")),
    }
}

/// Whether the device answers on its control port, as a sentence or
/// nothing at all.
///
/// Deliberately not fatal: an operator writing down a device's address
/// before plugging it in is doing the right thing, and refusing the save
/// would leave them with nowhere to put the answer.
pub fn reachability(endpoint: Option<&str>) -> Option<String> {
    let endpoint = endpoint?;
    let resolved: Vec<SocketAddr> = match endpoint.to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(_) => {
            return Some(format!(
                "{endpoint} could not be looked up — check the address for a typo."
            ))
        }
    };
    let Some(address) = resolved.first() else {
        return Some(format!("{endpoint} resolved to no address at all."));
    };
    match TcpStream::connect_timeout(address, REACH_TIMEOUT) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "Nothing answered at {endpoint} ({e}). If the device is switched off that is \
             expected; otherwise check the address and the cable."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn a_config() -> Config {
        let mut config = Config::default();
        config.network.interface = Some("en7".into());
        config.device.address = "10.9.9.2".into();
        config.bench.results = PathBuf::from("/tmp/results");
        config
    }

    #[test]
    fn one_changed_field_leaves_the_rest_alone() {
        let current = a_config();
        let changed = parse(&json!({ "interface": "en3" }), &current).unwrap();
        assert_eq!(changed.network.interface.as_deref(), Some("en3"));
        assert_eq!(changed.device.address, "10.9.9.2");
        assert_eq!(changed.bench.results, PathBuf::from("/tmp/results"));
    }

    #[test]
    fn the_whole_panel_round_trips_through_the_browser() {
        let current = a_config();
        let sent = json!({
            "interface": "en9",
            "device": { "address": "box.local", "port": 80 },
            "registry": {
                "address": "10.9.9.1",
                "port": 8235,
                "serve": true,
                "serve_port": 9235,
            },
            "send": {
                "first_group": "239.20.20.1",
                "last_group": "239.20.20.40",
                "port": 6000,
                "ttl": 8,
                "reserved": "239.10.10.0/24",
            },
            "receive": { "first_group": "239.30.30.1", "port": 5006 },
            "streams": { "directory": "/tmp/streams" },
            "bench": { "port": 9000, "results": "/tmp/elsewhere" },
        });
        let changed = parse(&sent, &current).unwrap();
        assert_eq!(changed.network.interface.as_deref(), Some("en9"));
        assert_eq!(changed.device.address, "box.local");
        assert_eq!(changed.device.port, 80);
        assert_eq!(
            changed.registry.endpoint().as_deref(),
            Some("10.9.9.1:8235")
        );
        assert!(changed.registry.serve);
        assert_eq!(changed.registry.serve_port, 9235);
        assert_eq!(
            changed.send.groups.first_group,
            Ipv4Addr::new(239, 20, 20, 1)
        );
        assert_eq!(
            changed.send.groups.last_group,
            Ipv4Addr::new(239, 20, 20, 40)
        );
        assert_eq!(changed.send.reserved_setting(), "239.10.10.0-239.10.10.255");
        // A first group moved alone takes its third octet's pool with it.
        assert_eq!(
            changed.receive.groups.last_group,
            Ipv4Addr::new(239, 30, 30, 254)
        );
        assert_eq!(changed.send.ttl, 8);
        assert_eq!(changed.receive.groups.port, 5006);
        assert_eq!(changed.bench.port, 9000);
        assert_eq!(changed.bench.results, PathBuf::from("/tmp/elsewhere"));
        assert_eq!(changed.streams.directory, PathBuf::from("/tmp/streams"));

        // And what the page is handed next time says the same thing.
        let shown = settings_json(&changed);
        assert_eq!(shown["device"]["address"], json!("box.local"));
        assert_eq!(shown["send"]["ttl"], json!(8));
        assert_eq!(
            shown["receive"]["describes"],
            json!("239.30.30.1–239.30.30.254 port 5006")
        );
    }

    /// ADR 0020's dropdown, round-tripped. The panel has to be able to say
    /// both normal things — "same as the media network" and "this one" —
    /// and neither of them may come back as "all of them".
    #[test]
    fn the_nmos_link_round_trips_and_its_first_option_stores_nothing() {
        let current = a_config();

        // Picking an interface writes its name.
        let out_of_band = parse(&json!({ "node": { "interface": "en0" } }), &current).unwrap();
        assert_eq!(out_of_band.node.interface.as_deref(), Some("en0"));
        assert_eq!(
            out_of_band.network.interface.as_deref(),
            Some("en7"),
            "choosing where NMOS runs must not move where the video goes"
        );

        // …and the first option stores nothing at all, so the machine goes
        // back to following the media network.
        let follows = parse(&json!({ "node": { "interface": "" } }), &out_of_band).unwrap();
        assert_eq!(follows.node.interface, None);
        assert_eq!(follows.node_interface().as_deref(), Some("en7"));

        // What the page is handed next time says the same thing, and says
        // what "same as the media network" currently resolves to so the
        // dropdown can show a name instead of a blank.
        let shown = settings_json(&follows);
        assert_eq!(shown["node"]["interface"], json!(""));
        assert_eq!(shown["node"]["follows_media"], json!("en7"));
        assert_eq!(
            settings_json(&out_of_band)["node"]["interface"],
            json!("en0")
        );
    }

    #[test]
    fn an_empty_number_box_keeps_the_old_value_rather_than_refusing_the_form() {
        let current = a_config();
        let changed = parse(&json!({ "device": { "port": "" } }), &current).unwrap();
        assert_eq!(changed.device.port, current.device.port);
    }

    #[test]
    fn clearing_a_text_box_clears_the_setting() {
        let mut current = a_config();
        current.registry.address = Some("10.9.9.1".into());
        let changed = parse(&json!({ "registry": { "address": "" } }), &current).unwrap();
        assert_eq!(changed.registry.address, None);
    }

    #[test]
    fn what_was_typed_wrong_comes_back_as_a_sentence_naming_the_field() {
        for (sent, needle) in [
            (json!({ "device": { "port": 0 } }), "device port has to be"),
            (
                json!({ "device": { "port": 99999 } }),
                "device port has to be",
            ),
            (
                json!({ "send": { "first_group": "not-an-address" } }),
                "is not an IPv4 address",
            ),
            (json!({ "send": { "ttl": 900 } }), "TTL has to be"),
            (
                json!({ "receive": { "last_group": "nope" } }),
                "is not an IPv4 address",
            ),
            (
                json!({ "send": { "reserved": "10.1.1.1" } }),
                "not a multicast group",
            ),
            (json!({ "bench": { "results": "" } }), "name a folder"),
            (json!({ "streams": { "directory": "" } }), "name a folder"),
            (json!({ "interface": 7 }), "should be text"),
        ] {
            let error = parse(&sent, &a_config()).unwrap_err();
            assert!(
                error.contains(needle),
                "{sent} said {error:?}, expected it to mention {needle:?}"
            );
        }
    }

    #[test]
    fn the_picker_says_why_an_interface_is_not_usable() {
        let interface = Interface {
            name: "en0".into(),
            index: 1,
            ipv4: vec![],
            netmask: vec![],
            flags: lunalux_net::InterfaceFlags {
                is_up: true,
                is_running: false,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(1500),
            mac: None,
        };
        let shown = describe_interface(&interface);
        assert_eq!(shown["usable"], json!(false));
        let note = shown["note"].as_str().unwrap();
        assert!(note.contains("no IPv4 address"), "{note}");
        assert!(note.contains("nothing plugged in"), "{note}");
    }

    /// A NIC with a real address and a netmask, for the same-subnet and
    /// multi-address checks — [`describe_interface`]'s own helper only
    /// covers the addressless shapes above.
    fn addressed(name: &str, ipv4: &[Ipv4Addr], netmask: &[Ipv4Addr]) -> Interface {
        Interface {
            name: name.into(),
            index: 1,
            ipv4: ipv4.to_vec(),
            netmask: netmask.to_vec(),
            flags: lunalux_net::InterfaceFlags {
                is_up: true,
                is_running: true,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(1500),
            mac: None,
        }
    }

    /// R-30's audit: `primary_ipv4` silently picks whichever address
    /// `getifaddrs` reported first. An interface with only one address has
    /// nothing to be silent about; one with several is told which is used.
    #[test]
    fn an_interface_with_more_than_one_address_says_which_one_is_used() {
        let one = addressed("en0", &[Ipv4Addr::new(10, 0, 0, 5)], &[]);
        let note = describe_interface(&one)["note"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!note.contains("first of"), "{note}");

        let several = addressed(
            "en0",
            &[Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(10, 0, 0, 6)],
            &[],
        );
        let note = describe_interface(&several)["note"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(note.contains("using 10.0.0.5 (the first of 2)"), "{note}");
    }

    /// R-26: the bridge at `10.0.0.104` and the media NIC at `10.0.0.100`,
    /// both `/24` — a real bench found this exact shape, and it is the OS
    /// that resolves it by guessing, not either interface being wrong.
    #[test]
    fn two_interfaces_on_one_subnet_are_named_for_the_operator() {
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let interfaces = vec![
            addressed("bridge0", &[Ipv4Addr::new(10, 0, 0, 104)], &[mask]),
            addressed("en5", &[Ipv4Addr::new(10, 0, 0, 100)], &[mask]),
        ];
        let note = same_subnet_note(&interfaces).expect("the collision is named");
        assert!(note.contains("bridge0"), "{note}");
        assert!(note.contains("en5"), "{note}");
        assert!(note.contains("10.0.0.0/24"), "{note}");
    }

    #[test]
    fn interfaces_on_different_subnets_earn_no_note() {
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let interfaces = vec![
            addressed("en0", &[Ipv4Addr::new(10, 0, 0, 5)], &[mask]),
            addressed("en5", &[Ipv4Addr::new(192, 168, 1, 5)], &[mask]),
        ];
        assert_eq!(same_subnet_note(&interfaces), None);
    }

    /// Loopback shares `127.0.0.0/8` with nothing that matters — excluding
    /// it keeps every machine's own `lo0` from being reported as a
    /// collision with itself-shaped virtual interfaces.
    #[test]
    fn loopback_is_never_part_of_a_same_subnet_note() {
        let interfaces = vec![
            Interface {
                flags: lunalux_net::InterfaceFlags {
                    is_up: true,
                    is_running: true,
                    is_loopback: true,
                    supports_multicast: true,
                },
                ..addressed(
                    "lo0",
                    &[Ipv4Addr::LOCALHOST],
                    &[Ipv4Addr::new(255, 0, 0, 0)],
                )
            },
            addressed(
                "lo1-fake",
                &[Ipv4Addr::new(127, 0, 0, 2)],
                &[Ipv4Addr::new(255, 0, 0, 0)],
            ),
        ];
        assert_eq!(same_subnet_note(&interfaces), None);
    }

    /// R-28: an addressless NMOS link used to produce two problems that
    /// contradicted each other — the correct blocking one from
    /// `Config::problems`, and `LOOPBACK_NOT_ADVERTISED` right under it
    /// insisting "everything on this machine still works". Only the first
    /// should appear once the interface itself is what is blocking.
    #[test]
    fn an_addressless_nmos_link_is_not_also_told_it_still_works() {
        let mut config = a_config();
        config.node.interface = Some("bridge0".into());
        let interfaces = vec![Interface {
            name: "bridge0".into(),
            index: 2,
            ipv4: vec![],
            netmask: vec![],
            flags: lunalux_net::InterfaceFlags {
                is_up: true,
                is_running: true,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(1500),
            mac: None,
        }];
        let shown = describe(&config, Path::new("/tmp/config.toml"), &interfaces, &[]);
        let problems = shown["problems"].as_array().expect("a problems list");

        let blocking: Vec<&Value> = problems
            .iter()
            .filter(|p| p["setting"] == "node.interface" && p["blocking"] == json!(true))
            .collect();
        assert_eq!(blocking.len(), 1, "{problems:#?}");
        assert!(
            blocking[0]["message"]
                .as_str()
                .unwrap()
                .contains("Thunderbolt Bridge"),
            "{problems:#?}"
        );

        assert!(
            !problems.iter().any(|p| p["message"]
                .as_str()
                .is_some_and(|m| m.contains("still work"))),
            "an addressless link cannot also be told everything still works: {problems:#?}"
        );
    }

    #[test]
    fn nothing_is_answering_on_a_port_nobody_is_listening_on() {
        // Port 1 on loopback: reserved, and nothing in CI listens there.
        let said = reachability(Some("127.0.0.1:1")).expect("an unreachable device is reported");
        assert!(said.starts_with("Nothing answered at"), "{said}");
        assert!(said.contains("127.0.0.1:1"), "{said}");
    }

    #[test]
    fn a_device_that_cannot_be_looked_up_says_so() {
        let said = reachability(Some("no-such-host.invalid:8090")).expect("a bad name is reported");
        assert!(said.contains("typo"), "{said}");
    }

    #[test]
    fn no_device_named_means_nothing_to_say() {
        assert_eq!(reachability(None), None);
    }

    /// ADR 0023's switch, through the panel and back — including the part
    /// an operator most needs to work, which is turning it *off* again.
    #[test]
    fn the_registry_switch_goes_both_ways() {
        let mut current = a_config();
        current.registry.serve = true;
        current.registry.serve_port = 9235;

        let settings = settings_json(&current);
        assert_eq!(settings["registry"]["serve"], json!(true));
        assert_eq!(settings["registry"]["serve_port"], json!(9235));

        let off = parse(&json!({ "registry": { "serve": false } }), &current).unwrap();
        assert!(!off.registry.serve);
        assert_eq!(
            off.registry.serve_port, 9235,
            "switching hosting off must not forget which port it was on"
        );
    }

    /// An invalid hosting port is a named problem rather than a silent
    /// default, which is the whole reason the panel validates at all (R-01).
    #[test]
    fn a_hosting_port_that_is_not_a_port_is_refused_by_name() {
        let current = a_config();
        let problem = parse(
            &json!({ "registry": { "serve": true, "serve_port": 70000 } }),
            &current,
        )
        .expect_err("70000 is not a port");
        assert!(problem.contains("registry hosting port"), "{problem}");
        assert!(problem.contains("70000"), "{problem}");

        let problem = parse(&json!({ "registry": { "serve": "yes" } }), &current)
            .expect_err("a switch is not text");
        assert!(problem.contains("serve"), "{problem}");
    }

    /// The two halves of the section are independent (ADR 0023): a machine
    /// may host a registry and still be told to register with another.
    #[test]
    fn hosting_and_finding_are_set_separately() {
        let current = a_config();
        let changed = parse(
            &json!({
                "registry": {
                    "address": "master.example",
                    "port": 80,
                    "serve": true,
                    "serve_port": 8235,
                },
            }),
            &current,
        )
        .unwrap();
        assert_eq!(
            changed.registry.endpoint().as_deref(),
            Some("master.example:80")
        );
        assert_eq!(changed.registry.serve_on(None), Some(8235));
    }
}
