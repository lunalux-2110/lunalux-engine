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
//! # This one listens to the network, unlike the page
//!
//! The bench page binds loopback and serves one operator (goal doc). The
//! Node API is the opposite by definition: a node nothing else on the
//! network can reach is not a node, and the whole point of M6 is a
//! controller on another machine finding this one. So it binds every
//! interface, on its own port, and serves the same unauthenticated
//! read-only view of this machine's senders that every NMOS node on a
//! plant does. There is nothing here that reaching the port does not
//! already imply: labels, formats, and the SDP of whatever is being
//! multicast to the network anyway.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use lunalux_config::Config;
use lunalux_nmos_node::{Identity, Node, NodeConfig, NodeInterface, STATE_FILE_NAME};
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

    for slot in &slots {
        let registration = slot.registration(bindings.clone());
        // The only way this fails is a key this file wrote, and slot names
        // were checked for exactly that when they were saved
        // (`lunalux_config::parse_slot_list`) — so a failure here is a bug
        // in one of those two places rather than anything an operator did.
        if let Err(e) = node.register_receiver(&registration) {
            eprintln!("lunalux-bench: cannot offer {}: {e}", registration.label);
        }
    }
}

/// The address this machine's node reaches the network by — the
/// configured media interface's, and `localhost` when no interface has
/// been chosen.
///
/// Public because the node's *name* is settled before the node exists:
/// `main` needs this to name the advertisement, and the App needs it to
/// qualify slot labels with the machine they are on. One answer, asked
/// for in one place, so those three cannot disagree.
pub fn host(config: &Config) -> String {
    // When there is no interface, this node genuinely is only reachable
    // from this machine, and saying "localhost" is truer than guessing at
    // a NIC nobody chose.
    config
        .interface(None)
        .and_then(|name| lunalux_net::find_interface(&name).ok().flatten())
        .and_then(|interface| interface.primary_ipv4())
        .map(|address| address.to_string())
        .unwrap_or_else(|| "localhost".to_string())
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
    let identity = Identity::open(config_path.with_file_name(STATE_FILE_NAME));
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
    crate::pattern_sender::declare(&node, config);
    node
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

    #[test]
    fn a_machine_with_no_interface_chosen_says_localhost_rather_than_guessing() {
        let dir = scratch("no-interface");
        let node = build(&Config::default(), &dir.join("config.toml"), 7811);
        let body = node
            .respond("GET", "/x-nmos/node/v1.3/self", None)
            .response
            .body;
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
            let body = node
                .respond("GET", "/x-nmos/node/v1.3/self", None)
                .response
                .body;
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

        let body = node
            .respond("GET", "/x-nmos/node/v1.3/senders", None)
            .response
            .body;
        let senders: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(senders[0]["interface_bindings"], serde_json::json!([]));
        std::fs::remove_dir_all(dir).ok();
    }
}
