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

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lunalux_bench::node;
use lunalux_config::Config;
use lunalux_nmos::{HttpTransport, Method, NmosClient, TcpTransport};
use lunalux_nmos_node::{Node, SenderRegistration};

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

/// A port nothing is using, found by asking the kernel for one and letting
/// it go. The node has to be *built* with the port it will serve on — the
/// port ends up in every URL it publishes — so binding zero and reading it
/// back afterwards is not open to us.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-node-api-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Bench's own node, hosted the way `main` hosts it, with one sender
/// registered — the state the machine is in while a Demo is sending.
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
        })
        .expect("our own sender must be describable to our own node");

        node::serve(
            Arc::clone(&node),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
        )
        .expect("the node must serve");
        Self {
            port,
            node,
            directory,
        }
    }

    fn client(&self) -> NmosClient<TcpTransport> {
        NmosClient::with_timeout("127.0.0.1", self.port, Duration::from_secs(5))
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
    assert_eq!(senders.len(), 1, "{senders:?}");
    let sender = &senders[0];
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
    assert_eq!(client.senders().unwrap().len(), 1);

    assert!(hosted.node.remove_sender("demo"));

    assert!(
        client.senders().unwrap().is_empty(),
        "the node kept advertising a sender that had stopped"
    );
    // Still a node, still answering — it simply has nothing to offer.
    assert!(client.is_reachable());
}

#[test]
fn the_client_reads_an_empty_receiver_list_rather_than_an_error() {
    let hosted = Hosted::start("receivers");
    let client = hosted.client();

    // Receivers are M6-04. Until then the honest answer to "what can I send
    // to this machine" is "nothing", and the client must be able to read
    // that as an answer rather than a fault.
    assert!(client.receivers().expect("receivers must list").is_empty());

    // The convenience wrapper does refuse, which is right: it exists for an
    // operator asking "which input do I patch", and there is none.
    assert!(client.video_receivers().is_err());
}

/// The one place the two halves disagree — recorded, not hidden.
///
/// [`NmosClient::transport_file`] builds an **IS-05** URL
/// (`/x-nmos/connection/v1.1/single/senders/<id>/transportfile`). That is
/// where the Blackmagic converter serves it, so it has always worked; but
/// it is a place the client *assumes* rather than one IS-04 told it about.
/// IS-04's own answer is the sender's `manifest_href`, which is a full URL
/// the sender publishes precisely so a controller does not have to guess.
///
/// So the client is the half that is wrong, and it is wrong in a way that
/// happens not to matter against hardware that also has IS-05. This node
/// has no IS-05 (M6-04's subject) and does not pretend to: serving one
/// route out of a Connection API would advertise a `staged`/`active`
/// surface that is not there, which is a worse lie than a 404.
///
/// Left for M6-04, which brings IS-05 to this crate and can decide both
/// halves at once. Meanwhile this test pins both facts: a controller that
/// follows IS-04 gets the transport file today, and our own client does not.
#[test]
fn transport_file_lives_where_is04_says_it_does_not_where_the_client_guesses() {
    let hosted = Hosted::start("manifest");
    let client = hosted.client();
    let sender = &client.senders().unwrap()[0];

    // What IS-04 says: follow the sender's own manifest_href.
    let listing = TcpTransport::new("127.0.0.1", hosted.port, Duration::from_secs(5))
        .request(Method::Get, "/x-nmos/node/v1.3/senders", None)
        .expect("the node must answer");
    let listed: serde_json::Value = serde_json::from_str(&listing.body).unwrap();
    let manifest_href = listed[0]["manifest_href"].as_str().unwrap();
    assert_eq!(
        manifest_href,
        format!(
            "http://localhost:{}/x-manifest/{}.sdp",
            hosted.port, sender.id
        )
    );

    let path = manifest_href
        .split_once(&format!(":{}", hosted.port))
        .expect("the href names this node's port")
        .1;
    let manifest = TcpTransport::new("127.0.0.1", hosted.port, Duration::from_secs(5))
        .request(Method::Get, path, None)
        .expect("the manifest must be fetchable");
    assert_eq!(manifest.status, 200);
    assert_eq!(
        manifest.body, SDP,
        "a controller following IS-04 must get the stream description verbatim"
    );

    // What our client does instead, and why it comes back empty-handed.
    let guessed = client.transport_file(sender);
    assert!(
        guessed.is_err(),
        "this node serves no IS-05, so the client's guessed path cannot work: {guessed:?}"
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
