//! Hosting this machine's NMOS node.
//!
//! ADR 0018: one IS-04 node per machine, and Bench is what hosts it. The
//! node itself is `lunalux-nmos-node` — a crate that knows nothing about
//! Bench — so everything in this file is the *hosting*: what only this
//! process can answer (which address, which interface, where the identity
//! file lives), and an HTTP server to put in front of it.
//!
//! Moving the node to a standalone daemon later means rewriting this file
//! somewhere else and changing nothing about the crate. The resources keep
//! their UUIDs, because those live in a file rather than in either program.
//!
//! # This one listens to one network, unlike the page — and unlike itself
//!
//! The bench page binds loopback and serves one operator (goal doc). The
//! Node API is not that: a node nothing else on the network can reach is
//! not a node, and the whole point of M6 is a controller on another
//! machine finding this one. So it listens to the network, on its own
//! port, and serves the same unauthenticated read-only view of this
//! machine's senders that every NMOS node on a plant does.
//!
//! **One network, though.** Until R-30 it bound `0.0.0.0` and its
//! advertisement went out on every interface the mDNS daemon had, which
//! nobody chose. Narrowing the announcement alone would only have hidden
//! the door: IS-05 is an unauthenticated PATCH that starts and stops
//! senders, so reachable-from-Wi-Fi is re-routable-from-Wi-Fi. It now
//! binds the resolved address of the **NMOS link** ([`nmos_link`]) — the
//! one interface an operator named — and ADR 0020 §4 records that
//! interface binding is LunaLux's whole security model at this stage.
//! Read-only or not, what is on the wire is this machine's identity and an
//! API that switches its senders on.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use lunalux_config::Config;
use lunalux_nmos::dnssd::InterfaceIndex;
use lunalux_nmos::registration::ResourceSet;
use lunalux_nmos_node::{Identity, Node, NodeConfig, NodeInterface, API_VERSION, STATE_FILE_NAME};
use lunalux_nmos_node::{ReceiverChange, SenderChange};
use tiny_http::{Header, Response, Server};

/// One worker is plenty: a controller polls a node a few times a second,
/// and the answers come out of a lock held for microseconds.
const WORKERS: usize = 2;

/// The one thing about a node an operator can reshape while it is
/// running, and how it is done.
///
/// M6-04 shipped four receivers as a compiled-in constant, arguing that
/// "a setting that changes how many resources a node advertises is a
/// setting that changes this machine's identity to every controller
/// watching". The owner's answer (M6-08) is that this is exactly the
/// operator's decision to make — *"i could decide i want to view 2
/// streams, it would only advertise 2 streams"* — so the slots come from
/// `[viewer] slots` and reshaping them is a first-class act rather than
/// an accident to be prevented.
///
/// What survives from M6-04 is everything that made it right: the slots
/// are declared up front (ADR 0018), so a controller can route here
/// before a window exists, and identity is per slot *name*, so keeping a
/// name keeps its UUID and a controller's saved route with it.
///
/// Registration is idempotent, so calling this on every launch — and
/// again after every Save — costs nothing when nothing changed: an
/// unchanged receiver keeps its version, its counter and whatever it is
/// carrying. Only slots that are genuinely new, renamed or gone move
/// `ver_rcv`, which is precisely what that counter is for.
pub fn declare_slots(node: &Node, config: &Config, machine_label: &str) {
    let bindings = node.interface_names();
    let slots = crate::slots::declared(config, machine_label);

    // Anything this node is advertising that the operator has not named
    // goes, so the machine offers exactly what they asked for and no
    // more. Its identity stays in the state file, so naming it again
    // brings back the same resource.
    let wanted: Vec<&str> = slots.iter().map(|slot| slot.key.as_str()).collect();
    for state in node.receiver_states() {
        let ours = crate::slots::name_of_key(&state.key).is_some();
        if ours && !wanted.contains(&state.key.as_str()) {
            node.remove_receiver(&state.key);
        }
    }

    // Read once per declaration rather than per slot: every slot opens the
    // same viewer, which finds its decoders in the same place.
    let media_types = crate::slots::decodable_media_types();
    for slot in &slots {
        let registration = slot.registration(bindings.clone(), media_types.clone());
        // The only way this fails is a key this file wrote, and slot names
        // were checked for exactly that when they were saved
        // (`lunalux_config::parse_slot_list`) — so a failure here is a bug
        // in one of those two places rather than anything an operator did.
        if let Err(e) = node.register_receiver(&registration) {
            eprintln!("lunalux-bench: cannot offer {}: {e}", registration.label);
        }
    }
}

/// Where this machine's NMOS node runs: the one interface it is
/// advertised on and serves IS-04/IS-05 from (ADR 0020).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NmosLink {
    /// The interface's kernel name, for a sentence an operator can act on.
    pub name: String,
    /// The address the node binds, publishes as its `href`, and is known
    /// by in the generated `LunaLux (<address>)` label.
    pub address: Ipv4Addr,
    /// What the mDNS daemon is told to advertise and browse on.
    pub index: InterfaceIndex,
}

/// Resolves the NMOS link from the settings, or says in one sentence why
/// this machine has no node.
///
/// **There is no fallback**, and that is the whole of R-30. An unresolved
/// interface used to become `kDNSServiceInterfaceIndexAny` and `0.0.0.0`
/// — this machine's label, its API endpoint and its resource list offered
/// to anything on the office Wi-Fi or a guest VLAN, and the reason R-26's
/// two Macs found each other over a network their video could never take.
/// ADR 0020 §3 rules that a node which does not come up is the better
/// failure, so an interface that has gone is an error with a name in it
/// rather than a quiet widening.
///
/// The index is resolved **once, at startup**, from the name. Kernel
/// indices are not stable across replugs (R-26 watched `en5` come back as
/// `en3`), so a link that has renumbered is a link this process no longer
/// holds — restarting Bench is what moves it, exactly as it is what moves
/// the node's address (`interfaces/configuration.md`).
pub fn nmos_link(config: &Config) -> Result<NmosLink, String> {
    let Some(name) = config.node_interface() else {
        return Err(
            "This machine's NMOS node is not running: no NMOS link is chosen, so there is no \
             network to advertise it on. Choose one in Settings — LunaLux will not fall back to \
             announcing itself on every network this machine is attached to."
                .to_string(),
        );
    };
    let found = lunalux_net::find_interface(&name)
        .ok()
        .flatten()
        .ok_or_else(|| {
            format!(
                "This machine's NMOS node is not running: there is no interface called {name} on \
                 this machine. Choose the NMOS link in Settings — LunaLux will not fall back to \
                 announcing itself somewhere nobody chose."
            )
        })?;
    let address = found.primary_ipv4().ok_or_else(|| {
        format!(
            "This machine's NMOS node is not running: {name} has no IPv4 address, so there is \
             nothing to advertise and nothing to serve the node API on."
        )
    })?;
    // The daemon does not run multicast DNS over loopback, so a loopback
    // link's kernel index would be a browse that can never hear anything.
    // Local-only is the daemon's own word for what this machine means when
    // it says loopback, and it still finds a node hosted here.
    let index = if found.flags.is_loopback {
        InterfaceIndex::LOCAL_ONLY
    } else {
        InterfaceIndex::new(found.index).ok_or_else(|| {
            format!(
                "This machine's NMOS node is not running: the kernel gave {name} no interface \
                 index, so LunaLux cannot confine the node to it."
            )
        })?
    };
    Ok(NmosLink {
        name,
        address,
        index,
    })
}

/// The address this machine's node reaches the network by — the NMOS
/// link's, and `localhost` when there is no usable link.
///
/// Public because the node's *name* is settled before the node exists:
/// `main` needs this to name the advertisement, and the App needs it to
/// qualify slot labels with the machine they are on. One answer, asked
/// for in one place, so those three cannot disagree.
///
/// Note which interface this is: the **control** one. A sender's SDP
/// connection address and every transport address handed out over IS-05
/// still come from the media interface, always, and are never substituted
/// with this merely because it is where the conversation is happening
/// (ADR 0020 §6). On a single-NIC machine they are the same address, which
/// is the degenerate case of the general model rather than the other way
/// round.
pub fn host(config: &Config) -> String {
    // When there is no link, this node genuinely is only reachable from
    // this machine, and saying "localhost" is truer than guessing at a NIC
    // nobody chose.
    nmos_link(config)
        .map(|link| link.address.to_string())
        .unwrap_or_else(|_| "localhost".to_string())
}

/// What this machine goes by on the network: `node.label` if the operator
/// set one, and the generated `LunaLux (<address>)` otherwise (M6-02).
///
/// The one place that composes it, so that the node's own name and the
/// machine half of every sender and slot label (ADR 0024, `slots.rs`)
/// cannot be computed two different ways.
pub fn machine_label(config: &Config) -> String {
    config.node_label(&host(config))
}

/// What the page's tab calls this machine (LX-07): `node.label` if the
/// operator set one, and otherwise the computer's own name — `the-brain`,
/// `prawnstar` — rather than [`machine_label`]'s generated
/// `LunaLux (<address>)`, because an operator with three machines' pages
/// open tells the tabs apart by the name they gave the computer.
pub(crate) fn tab_name(config: &Config) -> String {
    let chosen = config.node.label.trim();
    if !chosen.is_empty() {
        return chosen.to_string();
    }
    short_hostname().unwrap_or_else(|| machine_label(config))
}

/// `gethostname(3)` up to its first dot: macOS answers
/// `prawnstar.localdomain` or `prawnstar.local`, and the tab wants
/// `prawnstar`. `libc` is already this crate's dependency (R-24).
fn short_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid, correctly sized buffer for the duration of
    // the call; `gethostname` writes at most `buf.len()` bytes into it.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..len]);
    let short = name.split('.').next().unwrap_or_default().trim();
    (!short.is_empty()).then(|| short.to_string())
}

/// Builds this machine's node from its settings.
///
/// `config_path` is only used to place the identity state file *beside* the
/// settings file, which is ADR 0018's requirement: identity is not operator
/// policy, so it does not live in `config.toml` — but it belongs in the
/// same folder, because copying a machine's LunaLux folder should copy the
/// machine.
pub fn build(config: &Config, config_path: &Path, port: u16) -> Arc<Node> {
    let interface_name = config.interface(None).unwrap_or_default();
    let found = lunalux_net::find_interface(&interface_name)
        .ok()
        .flatten()
        .filter(|_| !interface_name.is_empty());

    // The address a controller will reach this node on, and the one that
    // ends up in every `manifest_href`.
    let host = host(config);

    // Only the configured media interface is advertised, and only if the
    // kernel gave it a hardware address — IS-04 identifies an interface by
    // its MAC so that topology discovery can line it up with a switch port,
    // and there is nothing honest to put there otherwise.
    let interfaces = found
        .as_ref()
        .and_then(|interface| {
            interface
                .mac
                .map(|mac| NodeInterface::from_mac(&interface.name, mac))
        })
        .into_iter()
        .collect();

    let host_for_label = host.clone();
    let mut identity = Identity::open(config_path.with_file_name(STATE_FILE_NAME));
    // Before the node reads a single id: G-02's positional sender keys
    // become ADR 0024's named ones, once, so that a machine upgrading into
    // named rows keeps the UUIDs every controller's saved routes point at
    // (`pattern_sender::legacy_migrations`). A no-op on every machine that
    // never ran that release, and on every start after the first.
    let migrated = crate::pattern_sender::migrate_identity(&mut identity);
    if migrated > 0 {
        lunalux_log::say!(
            "lunalux-bench: this machine's test pattern senders are now named rows; {migrated} \
             saved identities were carried over, so controllers keep the routes they have."
        );
    }
    let node = Arc::new(Node::new(
        NodeConfig {
            // Two Macs on one bench must not both be called "LunaLux",
            // which is the entire problem M6 exists to solve. `node.label`
            // is where an operator says which machine this is; empty — the
            // default — generates "LunaLux (<address>)", the address being
            // the only thing this process knows that tells them apart
            // (M6-02 proposed the setting, M6-03 implements it).
            label: config.node_label(&host),
            description: "LunaLux 2110 — senders and receivers on this machine".to_string(),
            host,
            port,
            interfaces,
            device_label: "LunaLux".to_string(),
            device_description: "LunaLux senders and receivers on this machine".to_string(),
        },
        identity,
    ));

    // This machine's standing destinations, as the operator declared
    // them. Done here as well as on every Save so that a node is never
    // briefly a node with nothing to route to.
    let machine_label = config.node_label(&host_for_label);
    declare_slots(&node, config, &machine_label);
    // …and the one source it offers, declared before it is sending
    // anything so a controller can route from it in one gesture (M6-07).
    crate::pattern_sender::declare(&node, config, &machine_label);
    node
}

/// This machine's node as a registry wants to read it: the same documents
/// it serves over IS-04, in the order a registry must be told about them.
///
/// Read **out of the node's own API** rather than assembled from its
/// internals, and that is the point. A registry's copy of this machine and
/// a controller's direct read of it are then the same documents by
/// construction, with no second serialiser to drift. It also keeps
/// `lunalux-nmos` — which owns the registration client — free of any
/// dependency on `lunalux-nmos-node`, a separation both crates' own docs
/// are explicit about.
///
/// Read with [`Node::read`], which carries out nothing: this runs on the
/// registrar's every tick, and a scheduled activation coming due here would
/// otherwise be done on the node and never reach a slot (N-09). Bench's own
/// timer is what acts on it.
///
/// A node that cannot answer its own `self` route has nothing worth
/// registering, and the set comes back with a null node rather than a
/// guess; `lunalux_nmos::registration` refuses that by name instead of
/// posting it.
pub fn resource_set(node: &Node) -> ResourceSet {
    let read = |path: &str| -> Option<serde_json::Value> {
        let answer = node.read(path);
        (answer.status == 200)
            .then(|| serde_json::from_str(&answer.body).ok())
            .flatten()
    };
    let list = |path: &str| match read(path) {
        Some(serde_json::Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let base = format!("/x-nmos/node/{API_VERSION}");

    ResourceSet {
        node: read(&format!("{base}/self")).unwrap_or(serde_json::Value::Null),
        devices: list(&format!("{base}/devices")),
        sources: list(&format!("{base}/sources")),
        flows: list(&format!("{base}/flows")),
        senders: list(&format!("{base}/senders")),
        receivers: list(&format!("{base}/receivers")),
    }
}

/// What a host does when one of its receivers changes.
///
/// An IS-05 activation is a request to *open a viewer window* (ADR 0018),
/// which only the App can do — so the doing is handed in rather than
/// reached for. It keeps this file able to serve a node with nothing behind
/// it, which is what the node's own tests need and what a future host that
/// shows streams some other way would want.
pub type ReceiverAction = Arc<dyn Fn(&ReceiverChange) + Send + Sync>;

/// What a host does when a controller starts or stops one of its senders
/// (M6-07). The sender-side twin of [`ReceiverAction`], and handed in for
/// exactly the same reason: starting a pattern generator is the App's job,
/// not this file's and not the crate's.
pub type SenderAction = Arc<dyn Fn(&SenderChange) + Send + Sync>;

/// Everything a host does about its own resources changing.
///
/// One value rather than two arguments so that adding the sender half did
/// not have to be visible at every call site that has nothing to say about
/// senders — and so the next resource that grows an activation does not
/// either.
#[derive(Clone)]
pub struct Actions {
    pub on_receiver: ReceiverAction,
    pub on_sender: SenderAction,
}

impl Actions {
    /// A host that opens windows and does nothing about its senders.
    pub fn receivers(on_receiver: ReceiverAction) -> Actions {
        Actions {
            on_receiver,
            ..ignore_changes()
        }
    }

    /// …and starts its senders too.
    pub fn with_senders(mut self, on_sender: SenderAction) -> Actions {
        self.on_sender = on_sender;
        self
    }
}

/// A host that has nothing to do about its own resources — for tests, and
/// for serving a node that has none.
pub fn ignore_changes() -> Actions {
    Actions {
        on_receiver: Arc::new(|_| {}),
        on_sender: Arc::new(|_| {}),
    }
}

/// Serves the Node API and the Connection API until the process stops.
pub fn serve(node: Arc<Node>, addr: SocketAddr, on_change: Actions) -> Result<(), String> {
    let server = Arc::new(
        Server::http(addr).map_err(|e| format!("cannot serve the NMOS node on {addr}: {e}"))?,
    );
    for _ in 0..WORKERS {
        let server = Arc::clone(&server);
        let node = Arc::clone(&node);
        let on_change = on_change.clone();
        std::thread::Builder::new()
            .name("bench-nmos-node".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    answer(&node, &on_change, request);
                }
            })
            .map_err(|e| format!("cannot start a thread for the NMOS node: {e}"))?;
    }
    Ok(())
}

/// Hands one request to the node and writes back what it answered.
///
/// Every header comes from the node — including the cross-origin header a
/// browser-based controller needs — so that a second host of the same crate
/// cannot accidentally serve a different-looking API.
fn answer(node: &Arc<Node>, on_change: &Actions, mut request: tiny_http::Request) {
    // Read the body before answering: an IS-05 PATCH carries the whole
    // point of the request in it, and tiny_http will not hand it over once
    // the response has gone out.
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    let answer = node.respond(request.method().as_str(), request.url(), Some(&body));

    // The window opens (or closes) — and the sender starts (or stops) —
    // before the controller is told the activation landed, so a controller
    // that immediately reads `active` and looks at the screen sees the
    // same story from both.
    for change in &answer.changes {
        (on_change.on_receiver)(change);
    }
    for change in &answer.sender_changes {
        (on_change.on_sender)(change);
    }

    let answer = answer.response;
    let mut response = Response::from_string(answer.body).with_status_code(answer.status);
    for (name, value) in &answer.headers {
        match Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            Ok(header) => response.add_header(header),
            // Unreachable with the headers the crate produces, and not
            // worth failing a response over if it ever were.
            Err(()) => continue,
        }
    }
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_node::SenderRegistration;
    use std::path::PathBuf;

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=LunaLux demo\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.21.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lunalux-bench-node-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// LX-07: the tab is the operator's name for the machine when they
    /// chose one, and the computer's own short name otherwise — never the
    /// generated `LunaLux (<address>)`, and never with a `.local` tail.
    #[test]
    fn the_tab_names_the_machine() {
        let mut config = Config::default();
        config.node.label = " Studio A wall ".to_string();
        assert_eq!(tab_name(&config), "Studio A wall");

        let short = short_hostname().expect("this machine has a name");
        assert!(!short.is_empty() && !short.contains('.'), "{short:?}");
        assert_eq!(tab_name(&Config::default()), short);
    }

    /// ADR 0020 §3, and the acceptance criterion R-30 was cut for: a
    /// configured interface that is not on this machine fails, by name,
    /// and does not quietly become "every interface".
    ///
    /// `en5-that-is-not-here` is R-26's own shape — an adapter replugged
    /// and renumbered, so the name in the file names nothing.
    #[test]
    fn an_nmos_link_that_is_not_on_this_machine_does_not_fall_back_to_everywhere() {
        let mut config = Config::default();
        config.node.interface = Some("en5-that-is-not-here".into());
        let refusal = nmos_link(&config).expect_err("a link that is not here cannot be resolved");
        assert!(refusal.contains("en5-that-is-not-here"), "{refusal}");
        assert!(
            refusal.contains("not running"),
            "the operator has to learn the node did not come up: {refusal}"
        );
        assert!(
            refusal.contains("will not fall back"),
            "and that nothing was announced in its place: {refusal}"
        );
        assert_eq!(
            host(&config),
            "localhost",
            "a node with no link has no network address to publish"
        );
    }

    /// The other half of "no implicit all-interfaces state": naming
    /// nothing anywhere is not a licence to broadcast everywhere.
    #[test]
    fn a_machine_that_names_no_interface_at_all_has_no_nmos_link() {
        let refusal =
            nmos_link(&Config::default()).expect_err("nothing named is not 'every interface'");
        assert!(refusal.contains("no NMOS link is chosen"), "{refusal}");
        assert!(refusal.contains("Settings"), "{refusal}");
    }

    /// Unset follows the media network, and the media network is where a
    /// single-NIC machine's node has always been — so a bench that sets
    /// nothing in `[node]` behaves exactly as it did.
    #[test]
    fn an_unset_nmos_link_follows_the_media_network() {
        let Some(real) = lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.is_usable_for_multicast() && i.primary_ipv4().is_some())
        else {
            eprintln!("skipped: this machine has no usable interface to resolve");
            return;
        };

        let mut config = Config::default();
        config.network.interface = Some(real.name.clone());
        let link = nmos_link(&config).expect("the media interface resolves");
        assert_eq!(link.name, real.name);
        assert_eq!(Some(link.address), real.primary_ipv4());
        assert_eq!(host(&config), link.address.to_string());

        // And naming it explicitly in `[node]` lands in the same place —
        // the single-NIC machine is the degenerate case of the two-network
        // model, not a different one.
        config.node.interface = Some(real.name.clone());
        assert_eq!(nmos_link(&config).expect("still resolves"), link);
    }

    #[test]
    fn a_machine_with_no_interface_chosen_says_localhost_rather_than_guessing() {
        let dir = scratch("no-interface");
        let node = build(&Config::default(), &dir.join("config.toml"), 7811);
        let body = node.read("/x-nmos/node/v1.3/self").body;
        let self_resource: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(self_resource["api"]["endpoints"][0]["host"], "localhost");
        assert_eq!(self_resource["href"], "http://localhost:7811/");
        assert_eq!(self_resource["label"], "LunaLux (localhost)");
        // No interface configured means no interface advertised — not a
        // NIC picked for the operator.
        assert_eq!(self_resource["interfaces"], serde_json::json!([]));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_identity_file_lands_beside_the_settings_file_not_inside_it() {
        let dir = scratch("beside");
        let config_path = dir.join("config.toml");
        let node = build(&Config::default(), &config_path, 7811);
        node.register_sender(&SenderRegistration {
            key: "demo".into(),
            label: "Demo".into(),
            description: String::new(),
            sdp: SDP.to_string(),
            interface_bindings: Vec::new(),
            controllable: false,
        })
        .unwrap();

        let state = dir.join(STATE_FILE_NAME);
        assert!(state.is_file(), "no identity file at {}", state.display());
        assert!(!config_path.exists(), "the settings file was written to");
        let written = std::fs::read_to_string(&state).unwrap();
        assert!(written.contains("sender:demo = "), "{written}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_node_keeps_its_identity_across_restarts() {
        let dir = scratch("restart");
        let config_path = dir.join("config.toml");
        let id_of = |node: &Arc<Node>| {
            let body = node.read("/x-nmos/node/v1.3/self").body;
            let value: serde_json::Value = serde_json::from_str(&body).unwrap();
            value["id"].as_str().unwrap().to_string()
        };

        let first = id_of(&build(&Config::default(), &config_path, 7811));
        // ADR 0018 asks for this to hold; ten restarts is the acceptance
        // criterion's own number.
        for restart in 0..10 {
            let again = id_of(&build(&Config::default(), &config_path, 7811));
            assert_eq!(
                again, first,
                "the node changed identity on restart {restart}"
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_sender_keeps_its_identity_across_restarts_too() {
        let dir = scratch("restart-sender");
        let config_path = dir.join("config.toml");
        let registration = SenderRegistration {
            key: "demo".into(),
            label: "Demo".into(),
            description: String::new(),
            sdp: SDP.to_string(),
            interface_bindings: Vec::new(),
            controllable: false,
        };

        let first = build(&Config::default(), &config_path, 7811)
            .register_sender(&registration)
            .unwrap();
        let second = build(&Config::default(), &config_path, 7811)
            .register_sender(&registration)
            .unwrap();
        assert_eq!(first, second);
        std::fs::remove_dir_all(dir).ok();
    }

    /// An interface with no hardware address cannot be advertised (IS-04
    /// identifies one by its MAC), so a sender must not claim to be bound
    /// to it. Loopback is the standing example, and it is the one this
    /// bench's own self-contained checks run on.
    #[test]
    fn a_sender_never_binds_to_an_interface_the_node_does_not_advertise() {
        let dir = scratch("bindings");
        let mut config = Config::default();
        config.network.interface = Some("lo0".into());
        let node = build(&config, &dir.join("config.toml"), 7811);

        assert!(
            node.interface_names().is_empty(),
            "loopback has no MAC, so there is nothing honest to advertise"
        );

        node.register_sender(&SenderRegistration {
            key: "demo".into(),
            label: "Demo".into(),
            description: String::new(),
            sdp: SDP.to_string(),
            interface_bindings: node.interface_names(),
            controllable: false,
        })
        .unwrap();

        let body = node.read("/x-nmos/node/v1.3/senders").body;
        let senders: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(senders[0]["interface_bindings"], serde_json::json!([]));
        std::fs::remove_dir_all(dir).ok();
    }
}
