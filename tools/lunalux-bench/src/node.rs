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
use tiny_http::{Header, Response, Server};

/// The port the Node API is served on until there is a setting for it.
///
/// One above the page's own 7810, so the pair reads as one tool's two
/// ports. Like `device.port`'s 8090 this is a starting value rather than a
/// registered one — IS-04 has no assigned port, and every implementation
/// picks its own. **A `node.port` setting is proposed to the architect in
/// M6-02's SESSION-NOTES**; `interfaces/configuration.md` is STABLE, so
/// this brief does not add a key to it. `--node-port` overrides for now.
pub const DEFAULT_NODE_PORT: u16 = 7811;

/// One worker is plenty: a controller polls a node a few times a second,
/// and the answers come out of a lock held for microseconds.
const WORKERS: usize = 2;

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
    // ends up in every `manifest_href`. The configured media interface's
    // address is the right answer when there is one; when there is not,
    // this node genuinely is only reachable from this machine, and saying
    // "localhost" is truer than guessing at a NIC nobody chose.
    let host = found
        .as_ref()
        .and_then(|interface| interface.primary_ipv4())
        .map(|address| address.to_string())
        .unwrap_or_else(|| "localhost".to_string());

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

    let identity = Identity::open(config_path.with_file_name(STATE_FILE_NAME));
    Arc::new(Node::new(
        NodeConfig {
            // Two Macs on one bench must not both be called "LunaLux",
            // which is the entire problem M6 exists to solve. The address
            // is the only thing this process knows that tells them apart
            // until there is a `node.label` setting for an operator to say
            // it properly (proposed alongside `node.port`).
            label: format!("LunaLux ({host})"),
            description: "LunaLux 2110 — senders and receivers on this machine".to_string(),
            host,
            port,
            interfaces,
            device_label: "LunaLux".to_string(),
            device_description: "LunaLux senders and receivers on this machine".to_string(),
        },
        identity,
    ))
}

/// Serves the Node API until the process stops.
pub fn serve(node: Arc<Node>, addr: SocketAddr) -> Result<(), String> {
    let server = Arc::new(
        Server::http(addr).map_err(|e| format!("cannot serve the NMOS node on {addr}: {e}"))?,
    );
    for _ in 0..WORKERS {
        let server = Arc::clone(&server);
        let node = Arc::clone(&node);
        std::thread::Builder::new()
            .name("bench-nmos-node".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    answer(&node, request);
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
fn answer(node: &Arc<Node>, request: tiny_http::Request) {
    let answer = node.respond(request.method().as_str(), request.url());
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
        let body = node.respond("GET", "/x-nmos/node/v1.3/self").body;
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
            let body = node.respond("GET", "/x-nmos/node/v1.3/self").body;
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
        })
        .unwrap();

        let body = node.respond("GET", "/x-nmos/node/v1.3/senders").body;
        let senders: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(senders[0]["interface_bindings"], serde_json::json!([]));
        std::fs::remove_dir_all(dir).ok();
    }
}
