//! The client and the node, introduced to each other for the first time.
//!
//! `lunalux-nmos` (the controller half, written against the Blackmagic
//! converter and hardware-proven since M2-08) and `lunalux-nmos-node` (this
//! sprint's node half, written against the IS-04 v1.3 specification) have
//! never met and share no code. Pointing one at the other is therefore two
//! independent readings of the same document checked against each other,
//! which is the point of M6-02's acceptance criterion.
//!
//! It is also the first end-to-end exercise of the node as a *hosted*
//! thing: a real socket, real HTTP, Bench's own hosting code.
//!
//! # What this found
//!
//! They agree about everything IS-04 covers. They disagree about one thing,
//! and the disagreement is recorded here rather than papered over —
//! `transport_file_lives_where_is04_says_it_does` has the detail.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lunalux_bench::node;
use lunalux_config::Config;
use lunalux_nmos::{HttpTransport, Method, NmosClient, StreamSource, TcpTransport};
use lunalux_nmos_node::{Node, ReceiverRegistration, SenderRegistration};
use lunalux_ports::free_port;

/// A transport file of the shape `lunalux-pattern` writes.
const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=LunaLux pattern\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.1/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-node-api-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The Test Pattern Sender rows an unconfigured machine advertises, with
/// the labels a controller reads — the default `[sender] rows` qualified
/// by this machine's node label (ADR 0024). Composed the way `node::build`
/// composes it, so the test asks the same question the node answered.
fn standing_rows() -> Vec<lunalux_bench::pattern_sender::Row> {
    let config = Config::default();
    lunalux_bench::pattern_sender::declared(&config, &node::machine_label(&config))
}

/// Bench's own node, hosted the way `main` hosts it, with one sender
/// registered beside the standing Pattern sender every LunaLux machine
/// offers (M6-07) — the state the machine is in while something started by
/// hand is on the wire.
struct Hosted {
    port: u16,
    node: Arc<Node>,
    directory: PathBuf,
}

impl Hosted {
    fn start(name: &str) -> Self {
        let directory = scratch(name);
        let port = free_port();
        let node = node::build(&Config::default(), &directory.join("config.toml"), port);
        node.register_sender(&SenderRegistration {
            key: "demo".into(),
            label: "LunaLux Demo — 100% colour bars, 1920x1080@60".into(),
            description: "LunaLux Bench pattern sender on 239.21.10.1:5004".into(),
            sdp: SDP.to_string(),
            interface_bindings: Vec::new(),
            controllable: false,
        })
        .expect("our own sender must be describable to our own node");

        node::serve(
            Arc::clone(&node),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
            node::ignore_changes(),
        )
        .expect("the node must serve");
        Self {
            port,
            node,
            directory,
        }
    }

    /// A LunaLux Viewer window, registered the way the node service files
    /// one (V-06): `lunalux-viewer:window/<id>`, labelled with the machine
    /// and the name the operator gave it.
    fn open_viewer_window(&self) {
        self.node
            .register_receiver(&ReceiverRegistration {
                key: lunalux_bench::viewer_app::window_key("1"),
                label: "LunaLux (localhost).viewer.Pikachu".into(),
                description: "A LunaLux Viewer window on this machine.".into(),
                interface_bindings: Vec::new(),
                media_types: vec!["video/raw".into()],
                max_udp: None,
            })
            .expect("a window's receiver registers");
    }

    fn client(&self) -> NmosClient<TcpTransport> {
        NmosClient::with_timeout("127.0.0.1", self.port, Duration::from_secs(5))
    }

    /// The sender this test registered, told apart from the standing one
    /// the node declares for itself.
    fn started_by_hand(&self, client: &NmosClient<TcpTransport>) -> lunalux_nmos::Sender {
        client
            .senders()
            .expect("senders must list")
            .into_iter()
            .find(|sender| sender.label.starts_with("LunaLux Demo"))
            .expect("the sender registered above")
    }
}

impl Drop for Hosted {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

#[test]
fn the_client_finds_our_node_answering_and_lists_the_sender_it_advertises() {
    let hosted = Hosted::start("lists");
    let client = hosted.client();

    assert!(
        client.is_reachable(),
        "our own node did not answer our own client"
    );

    let senders = client.senders().expect("senders must list");
    let rows = standing_rows();
    assert_eq!(senders.len(), 1 + rows.len(), "{senders:?}");
    // The ones this machine always offers, declared before they are
    // sending so a controller can route from one in one gesture (M6-07,
    // one per row at G-02, named and machine-qualified at ADR 0024).
    for row in &rows {
        assert!(
            senders.iter().any(|sender| sender.label == row.label),
            "{} is not offered: {senders:?}",
            row.label
        );
    }
    let sender = hosted.started_by_hand(&client);
    let sender = &sender;
    assert_eq!(
        sender.label,
        "LunaLux Demo — 100% colour bars, 1920x1080@60"
    );
    assert_eq!(
        sender.description,
        "LunaLux Bench pattern sender on 239.21.10.1:5004"
    );
    assert_eq!(
        sender.display_name(),
        sender.description,
        "a person should see what the sender is, not a UUID"
    );
}

#[test]
fn a_sender_that_stops_stops_being_listed() {
    let hosted = Hosted::start("stops");
    let client = hosted.client();
    assert_eq!(client.senders().unwrap().len(), 1 + standing_rows().len());

    assert!(hosted.node.remove_sender("demo"));

    // The one that existed only while it was on the wire is gone; the
    // standing Pattern senders stay, because taking them off the network
    // between runs would take away the thing a controller would use to
    // start them (M6-07).
    let mut left: Vec<String> = client
        .senders()
        .unwrap()
        .into_iter()
        .map(|sender| sender.label)
        .collect();
    left.sort();
    let mut expected: Vec<String> = standing_rows().into_iter().map(|row| row.label).collect();
    expected.sort();
    assert_eq!(left, expected);
    assert!(client.is_reachable());
}

/// V-06: the engine advertises no destinations of its own — the owner
/// saw three patchable viewer windows when one had been opened. What a
/// controller finds here is what applications registered: a Viewer window
/// that exists, and nothing for one that does not.
#[test]
fn the_client_reads_only_the_viewer_windows_that_exist() {
    let hosted = Hosted::start("receivers");
    let client = hosted.client();
    assert!(
        client.receivers().expect("receivers must list").is_empty(),
        "a fresh engine advertises no viewer receivers of its own"
    );

    hosted.open_viewer_window();
    let receivers = client.receivers().expect("receivers must list");
    let names: Vec<&str> = receivers.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(names, ["LunaLux (localhost).viewer.Pikachu"]);

    // Every one of them belongs to the device that publishes the
    // connection API — which is what tells a controller where to PATCH.
    let device = &client.devices().unwrap()[0];
    for receiver in &receivers {
        assert_eq!(receiver.device_id, device.id);
    }
    let api = device
        .connection_api("this machine")
        .expect("this node offers connection management now");
    assert_eq!(api.version.to_string(), "v1.1");
    assert!(
        api.base_url.ends_with("/x-nmos/connection/v1.1"),
        "{}",
        api.base_url
    );
}

/// The end-to-end this whole sprint was for: **our own controller routing a
/// stream to our own machine**, with the client and the node still never
/// having been written for each other.
///
/// `lunalux-nmos` was written against the Blackmagic converter; this node
/// was written against the specification. M6-02 found one disagreement
/// between them and M6-05 settled it. This is the other direction — the
/// same client, the same PATCH it sends real hardware, arriving here.
#[test]
fn our_own_client_routes_a_stream_to_our_own_node_and_reads_it_back() {
    let hosted = Hosted::start("patch-ourselves");
    hosted.open_viewer_window();
    let client = hosted.client();
    let receiver = client
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.label.ends_with(".viewer.Pikachu"))
        .expect("the Viewer window is one of this machine's destinations");

    // Nothing is routed here yet, and that reads as "off" rather than as a
    // fault.
    let before = client.receiver_active(&receiver).unwrap();
    assert!(!before.enabled);
    assert_eq!(before.listening_to, None);

    client
        .patch_receiver(&receiver, StreamSource::Sdp(SDP), true)
        .expect("our own client must be able to route to our own node");

    let after = client.receiver_active(&receiver).unwrap();
    assert!(after.enabled, "the activation did not stick");
    assert_eq!(
        after.listening_to.map(|d| d.to_string()).as_deref(),
        Some("239.21.10.1:5004"),
        "the node worked its transport parameters out of the SDP it was given"
    );

    // IS-04 says the same thing, for a controller reading only the Node API.
    let listed = client
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.id == receiver.id)
        .unwrap();
    assert_eq!(listed.label, "LunaLux (localhost).viewer.Pikachu");

    // And unpatching puts it back, confirmed the same way.
    client.disconnect_receiver(&receiver).unwrap();
    assert!(!client.receiver_active(&receiver).unwrap().enabled);
}

/// The one place the two halves used to disagree — now settled.
///
/// M6-02 found this and recorded it rather than fixing it: our client built
/// an **IS-05** URL for a sender's transport file
/// (`/x-nmos/connection/v1.1/single/senders/<id>/transportfile`), which is
/// where the Blackmagic converter happens to serve it, so it had always
/// worked. IS-04's own answer is the sender's `manifest_href` — a full URL
/// the sender publishes precisely so a controller does not have to guess —
/// and the client was the half that was wrong.
///
/// M6-05 fixed it, and this node is why it mattered: it serves no IS-05
/// (M6-04's subject) and does not pretend to, since advertising a
/// `staged`/`active` surface that is not there would be a worse lie than a
/// 404. Before the fix, our own senders were unreadable by our own client.
/// After it, they are readable by any controller that follows IS-04 —
/// which is what makes this machine patchable onto other people's
/// receivers before it can be patched onto itself.
///
/// It also pins the *cross-spelling* case, and by accident rather than by
/// construction: this node writes `localhost` into its hrefs while the
/// client reaches it at `127.0.0.1`. Comparing those two as strings would
/// refuse a URL that is perfectly reachable, so `TcpTransport` does not
/// compare them — it connects.
#[test]
fn the_client_reads_our_own_senders_transport_file_from_the_address_is04_publishes() {
    let hosted = Hosted::start("manifest");
    let client = hosted.client();
    let sender = hosted.started_by_hand(&client);
    let sender = &sender;

    // What IS-04 says, read straight off the wire.
    let listing = TcpTransport::new("127.0.0.1", hosted.port, Duration::from_secs(5))
        .request(Method::Get, "/x-nmos/node/v1.3/senders", None)
        .expect("the node must answer");
    let listed: serde_json::Value = serde_json::from_str(&listing.body).unwrap();
    let manifest_href = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|listed| listed["id"] == serde_json::json!(sender.id))
        .expect("the node lists the sender the client found")["manifest_href"]
        .as_str()
        .unwrap();
    assert_eq!(
        manifest_href,
        format!(
            "http://localhost:{}/x-manifest/{}.sdp",
            hosted.port, sender.id
        )
    );
    assert_eq!(
        sender.manifest_href, manifest_href,
        "the client carries the address the node published, verbatim"
    );

    // And what the client now does with it: no guessing, no IS-05.
    assert_eq!(
        client
            .transport_file(sender)
            .expect("the client must follow the published address"),
        SDP,
        "a controller following IS-04 gets the stream description verbatim"
    );

    // M6-04 gave this node a connection API, and the sender's transport
    // file still does not come from it: a manifest is IS-04's answer and
    // stays IS-04's answer whether or not IS-05 exists beside it.
    let device = &client.devices().unwrap()[0];
    assert!(
        device.connection_api("this machine").is_ok(),
        "this node manages connections for its receivers now"
    );
}

#[test]
fn every_resource_the_node_publishes_is_reachable_by_the_id_it_published() {
    let hosted = Hosted::start("graph");
    let transport = TcpTransport::new("127.0.0.1", hosted.port, Duration::from_secs(5));
    let get = |path: &str| -> serde_json::Value {
        let response = transport
            .request(Method::Get, path, None)
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(response.status, 200, "{path}");
        serde_json::from_str(&response.body).unwrap_or_else(|e| panic!("{path}: {e}"))
    };

    let self_resource = get("/x-nmos/node/v1.3/self");
    let device = get("/x-nmos/node/v1.3/devices")[0].clone();
    let sender = get("/x-nmos/node/v1.3/senders")[0].clone();
    let flow = get(&format!(
        "/x-nmos/node/v1.3/flows/{}",
        sender["flow_id"].as_str().unwrap()
    ));
    let source = get(&format!(
        "/x-nmos/node/v1.3/sources/{}",
        flow["source_id"].as_str().unwrap()
    ));

    assert_eq!(device["node_id"], self_resource["id"]);
    assert_eq!(sender["device_id"], device["id"]);
    assert_eq!(flow["device_id"], device["id"]);
    assert_eq!(source["device_id"], device["id"]);
    assert!(device["senders"]
        .as_array()
        .unwrap()
        .contains(&sender["id"]));

    // The flow is the stream the SDP describes, read back off the wire.
    assert_eq!(flow["frame_width"], 1920);
    assert_eq!(flow["frame_height"], 1080);
    assert_eq!(
        flow["grain_rate"],
        serde_json::json!({"numerator": 60, "denominator": 1})
    );
    assert_eq!(flow["media_type"], "video/raw");
    assert_eq!(flow["colorspace"], "BT709");
    assert_eq!(source["clock_name"], self_resource["clocks"][0]["name"]);
}

#[test]
fn the_served_api_carries_the_headers_a_browser_based_controller_needs() {
    let hosted = Hosted::start("headers");
    // tiny_http gives no access to response headers from this side, so the
    // check is on the raw socket: a controller in a browser is refused by
    // its own runtime, not by us, if these are missing.
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", hosted.port)).unwrap();
    stream
        .write_all(
            b"GET /x-nmos/node/v1.3/self HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();

    let head = raw.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    assert!(head.contains("access-control-allow-origin: *"), "{head}");
    // The AMWA suite reports a redundant charset parameter on JSON.
    assert!(!head.contains("charset"), "{head}");
}
