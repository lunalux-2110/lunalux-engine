//! The two halves, introduced to each other over a real socket.
//!
//! Everything below drives [`Client`] against [`Service`] through HTTP on
//! `127.0.0.1`, with a node behind it answering IS-04 and IS-05 for real —
//! which is the whole of N-03's acceptance minus OBS. What it proves is
//! what a person at a bench would check: a source appears in the node, a
//! rename follows it, a quit takes it away and brings it back with the same
//! id, a controller's PATCH reaches the app, and none of it needs the
//! service to be there to keep working.
//!
//! The little server here is the host: eight lines of `tiny_http`-shaped
//! work done with [`TcpListener`] instead, because a library crate does not
//! take an HTTP server dependency to test itself (Bench is the real host,
//! and `tools/lunalux-bench/tests/node_service.rs` drives *that* one).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::{wire, Build, Client, Service};

/// The audio essence's own transport file, as an app registering a
/// 2110-30 sender hands it over.
const AUDIO_SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=LunaLux pattern\r\n\
    t=0 0\r\n\
    m=audio 5006 RTP/AVP 97\r\n\
    c=IN IP4 239.21.10.2/64\r\n\
    a=rtpmap:97 L24/48000/2\r\n\
    a=ptime:1\r\n\
    a=mediaclk:direct=0\r\n";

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

/// A host: the node, the service, and enough HTTP to reach them.
struct Hosted {
    port: u16,
    service: Arc<Service>,
    /// Requests this host has answered. Counted here rather than in the
    /// service, because what it is for is a test about a *client* that will
    /// not stop asking, and a production counter for that would be surface
    /// nothing else reads.
    served: Arc<AtomicUsize>,
    /// Set by [`Hosted::close`]: the accept thread lets the listener go.
    closed: Arc<std::sync::atomic::AtomicBool>,
    accepting: Option<std::thread::JoinHandle<()>>,
}

impl Hosted {
    fn start() -> Hosted {
        Hosted::with_service(Service::new)
    }

    fn with_service(make: impl FnOnce(Arc<Node>) -> Service) -> Hosted {
        Hosted::on(TcpListener::bind("127.0.0.1:0").expect("a free port"), make)
    }

    /// A host on a port somebody else was on a moment ago — the Bench that
    /// replaces another on the port the settings file names.
    fn on_port(port: u16, make: impl FnOnce(Arc<Node>) -> Service) -> Hosted {
        let deadline = Instant::now() + Duration::from_secs(5);
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => break listener,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("port {port} never came free: {e}"),
            }
        };
        Hosted::on(listener, make)
    }

    fn on(listener: TcpListener, make: impl FnOnce(Arc<Node>) -> Service) -> Hosted {
        Hosted::with_identity(listener, Identity::in_memory(), make)
    }

    /// A host whose node keeps its state in files, as Bench's does — what a
    /// test of a *restart* needs, since the node remembers across one
    /// through them. `port` 0 for any free one.
    fn stateful(
        port: u16,
        state: &std::path::Path,
        make: impl FnOnce(Arc<Node>) -> Service,
    ) -> Hosted {
        let listener = if port == 0 {
            TcpListener::bind("127.0.0.1:0").expect("a free port")
        } else {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match TcpListener::bind(("127.0.0.1", port)) {
                    Ok(listener) => break listener,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(e) => panic!("port {port} never came free: {e}"),
                }
            }
        };
        Hosted::with_identity(listener, Identity::open(state), make)
    }

    fn with_identity(
        listener: TcpListener,
        identity: Identity,
        make: impl FnOnce(Arc<Node>) -> Service,
    ) -> Hosted {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: MACHINE.to_string(),
                ..NodeConfig::default()
            },
            identity,
        ));
        let service = Arc::new(make(Arc::clone(&node)));
        let port = listener.local_addr().unwrap().port();

        // The same shape Bench serves with: a few threads, each taking a
        // whole request and answering it. Enough of them that a parked long
        // poll never starves the rest.
        // One thread owns the listener and hands each connection to a thread
        // of its own — the shape that lets [`Hosted::close`] give the port
        // back the moment it is asked, the way a quitting Bench does, even
        // while a long poll is still being answered. Non-blocking so the
        // accept loop can see it has been closed.
        listener.set_nonblocking(true).unwrap();
        let served = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accepting = {
            let service = Arc::clone(&service);
            let served = Arc::clone(&served);
            let closed = Arc::clone(&closed);
            Some(std::thread::spawn(move || {
                while !closed.load(Ordering::SeqCst) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    let _ = stream.set_nonblocking(false);
                    served.fetch_add(1, Ordering::Relaxed);
                    let service = Arc::clone(&service);
                    std::thread::spawn(move || answer(&service, stream));
                }
            }))
        };
        Hosted {
            port,
            service,
            served,
            closed,
            accepting,
        }
    }

    /// Bench quits: the port closes. A long poll already being answered
    /// finishes on the service's own patience — which a test that quits a
    /// host sets short, since a real Bench exiting takes that socket with
    /// it at once and this one cannot (macOS will not `shutdown` a socket
    /// its peer has half-closed, and a request's client always has).
    fn close(mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(thread) = self.accepting.take() {
            let _ = thread.join();
        }
    }

    /// How many requests this host has answered.
    fn requests(&self) -> usize {
        self.served.load(Ordering::Relaxed)
    }

    fn node(&self) -> &Arc<Node> {
        self.service.node()
    }

    /// This machine's receivers, as a controller reading IS-04 sees them.
    fn advertised(&self) -> Vec<Value> {
        let body = self.node().read("/x-nmos/node/v1.3/receivers").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn advertised_receiver(&self, label: &str) -> Option<Value> {
        self.advertised()
            .into_iter()
            .find(|receiver| receiver["label"] == named(label))
    }

    /// This machine's senders, as a controller reading IS-04 sees them.
    fn advertised_sender(&self, label: &str) -> Option<Value> {
        let body = self.node().read("/x-nmos/node/v1.3/senders").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|sender| sender["label"] == named(label))
    }

    /// A controller enables or disables one of this machine's senders.
    fn patch_sender(&self, sender_id: &str, body: Value) {
        self.patch_resource("senders", sender_id, body)
    }

    /// A controller routes a stream to one of this machine's receivers, and
    /// the host does what every host of this crate must: hand each change
    /// to whoever owns the resource.
    fn patch(&self, receiver_id: &str, body: Value) {
        self.patch_resource("receivers", receiver_id, body)
    }

    /// The half of the host's own timer that Bench's reconcile tick runs
    /// after its sweep: hand every activation come due (a scheduled one, or
    /// a route put back on a controller's behalf) to whoever owns it. The
    /// sweep is left to each test, because a test with a lease of zero
    /// would otherwise evict its client on every tick.
    fn tick(&self) {
        for change in self.node().due_activations() {
            self.service.claim_receiver_change(&change);
        }
        for change in self.node().due_sender_activations() {
            self.service.claim_sender_change(&change);
        }
    }

    fn patch_resource(&self, kind: &str, id: &str, body: Value) {
        let answer = self.node().respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/{kind}/{id}/staged"),
            Some(&body.to_string()),
        );
        assert!(
            (200..300).contains(&answer.response.status),
            "the patch was refused: {}",
            answer.response.body
        );
        for change in &answer.changes {
            self.service.claim_receiver_change(change);
        }
        for change in &answer.sender_changes {
            self.service.claim_sender_change(change);
        }
    }
}

/// One request in, one answer out.
fn answer(service: &Arc<Service>, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => return,
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if raw.len() >= split + 4 + length {
            let body = String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string();
            break (head, body);
        }
    };

    let mut start = head.lines().next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let answer = service.respond(&method, &path, Some(&body));
    let payload = answer.body.to_string();
    let response = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: \
         {}\r\n\r\n{payload}",
        answer.status,
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Waits for something to become true, so a test never sleeps longer than
/// it has to and never fails because a background thread was a moment late.
fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("waited five seconds for {what}");
}

/// What the host's node is called — the machine every app's label leads
/// with (N-28).
const MACHINE: &str = "the-brain";

/// What a controller sees an app's `label` as: the machine first.
fn named(label: &str) -> String {
    format!("{MACHINE} · {label}")
}

fn obs(port: u16) -> Client {
    Client::attach("lunalux-obs", &format!("{}", std::process::id()), port)
}

/// N-03's first acceptance line, minus OBS: a source that registers itself
/// is in the node's IS-04, under the name the operator gave it, with nobody
/// having pasted anything.
#[test]
fn a_source_that_registers_itself_appears_in_the_nodes_is04() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "An OBS source on this machine", None);

    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let receiver = hosted.advertised_receiver("Camera 4").expect("registered");
    assert_eq!(
        receiver["key"],
        Value::Null,
        "the node publishes ids, not keys"
    );
    assert!(receiver["id"].as_str().is_some());
    assert_eq!(receiver["format"], "urn:x-nmos:format:video");

    let presence = client.presence();
    assert!(presence.attached, "{}", presence.note);
    assert!(presence.note.contains("registered"), "{}", presence.note);
}

/// OBS-10: a source that will decode PyroWave says so, through the
/// service, as the IS-04 `caps` a controller routes by — and one that says
/// nothing is still `video/raw` alone.
#[test]
fn a_receiver_that_can_decode_pyrowave_advertises_it() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("plain", "Camera 4", "", None);
    client.register_receiver_accepting(
        "decoding",
        "Camera 5",
        "",
        None,
        &["video/raw", "video/pyrowave"],
    );

    until("both sources to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
            && hosted.advertised_receiver("Camera 5").is_some()
    });
    let plain = hosted.advertised_receiver("Camera 4").expect("registered");
    assert_eq!(
        plain["caps"]["media_types"],
        serde_json::json!(["video/raw"])
    );
    let decoding = hosted.advertised_receiver("Camera 5").expect("registered");
    assert_eq!(
        decoding["caps"]["media_types"],
        serde_json::json!(["video/raw", "video/pyrowave"])
    );
}

/// ADR 0035 decision 4: every receiver an app registers through the
/// service gets this machine's own cap — computed once, told to the
/// service by its host — without the app saying anything about it, beside
/// `media_types`. Nothing set is nothing advertised.
#[test]
fn every_receiver_advertises_the_hosts_max_udp_cap() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("plain", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let before = hosted.advertised_receiver("Camera 4").expect("registered");
    assert_eq!(
        before["caps"].get("constraint_sets"),
        None,
        "nothing told the service yet is nothing advertised"
    );

    hosted.service.set_max_udp_provider(|| Some(8960));
    client.register_receiver("second", "Camera 5", "", None);
    until("the second source to reach the node", || {
        hosted.advertised_receiver("Camera 5").is_some()
    });
    let second = hosted.advertised_receiver("Camera 5").expect("registered");
    assert_eq!(
        second["caps"]["constraint_sets"],
        serde_json::json!([{ "urn:x-lunalux:cap:transport:max_udp": { "maximum": 8960 } }])
    );
}

/// The owner's requirement, end to end: *"the name of the source in OBS
/// should enumerate in NMOS even if the user changes the source name after
/// creation."*
#[test]
fn a_rename_follows_the_source_and_the_identity_does_not_move() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let before = hosted.advertised_receiver("Camera 4").unwrap();

    // The operator renames it in OBS; the plugin re-registers the same key.
    client.register_receiver("3f2a", "Camera 4 — wide", "", None);
    until("the rename to reach the node", || {
        hosted.advertised_receiver("Camera 4 — wide").is_some()
    });
    let after = hosted.advertised_receiver("Camera 4 — wide").unwrap();

    assert_eq!(before["id"], after["id"], "a rename is not a new resource");
    assert_ne!(
        before["version"], after["version"],
        "but a controller has to notice the label changed"
    );
    assert_eq!(hosted.advertised().len(), 1, "and there is still one of it");
}

/// Quitting cleanly takes the resource off the node — an OBS source is an
/// app's resource, not a standing offer by the machine (ADR 0022 §5) — and
/// coming back brings the same one, which is what makes a controller's
/// route survive a restart.
#[test]
fn quitting_removes_the_resource_and_relaunching_brings_the_same_one_back() {
    let hosted = Hosted::start();
    let first = {
        let client = obs(hosted.port);
        client.register_receiver("3f2a", "Camera 4", "", None);
        until("the source to reach the node", || {
            hosted.advertised_receiver("Camera 4").is_some()
        });
        // …the client is dropped at the end of this block: OBS quits.
        hosted.advertised_receiver("Camera 4").unwrap()["id"].clone()
    };
    until("the resource to leave the node", || {
        hosted.advertised().is_empty()
    });

    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to come back", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    assert_eq!(
        hosted.advertised_receiver("Camera 4").unwrap()["id"],
        first,
        "the same source next launch is the same NMOS resource"
    );
}

/// The crash: nothing detaches, the lease runs out, the resources go — and
/// the client, which is still alive and simply lost its attachment, gets
/// itself back on the node without anybody asking it to.
#[test]
fn a_lease_that_runs_out_clears_the_resources_and_the_client_comes_back() {
    let hosted = Hosted::with_service(|node| {
        Service::with_timing(node, Duration::from_millis(0), Duration::from_millis(50))
    });
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let before = hosted.advertised_receiver("Camera 4").unwrap()["id"].clone();

    // Every attachment is already past its lease; this is the sweep a host
    // runs on its own timer finding a client that has stopped renewing.
    let notes = hosted.service.sweep();
    assert!(!notes.is_empty(), "the sweep had something to say");
    assert!(notes[0].contains("lunalux-obs"), "{}", notes[0]);

    // The client is not dead, only evicted: it attaches again and puts
    // everything back, with the identity the node kept.
    until("the client to re-register itself", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    assert_eq!(
        hosted.advertised_receiver("Camera 4").unwrap()["id"],
        before
    );
}

/// A controller patches a stream *to* the OBS source, and the source learns
/// about it — the whole point of registering at all.
#[test]
fn a_controllers_patch_reaches_the_app_that_owns_the_receiver() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let id = hosted.advertised_receiver("Camera 4").unwrap()["id"]
        .as_str()
        .expect("an id")
        .to_string();

    hosted.patch(
        &id,
        json!({
            "sender_id": Value::Null,
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        }),
    );

    // The first thing a fresh attachment collects is the node's own view of
    // what it just registered — "nothing is routed here" — because a resync
    // is how a client that was away catches up (ADR 0022: state, not
    // edges). The activation is the one that says something *is*.
    let mut arrived = None;
    until("the activation to reach the app", || {
        if let Some(change) = client.take_change("3f2a") {
            let switched_on = change.receiving;
            arrived = Some(change);
            return switched_on;
        }
        false
    });
    let change = arrived.expect("an activation");
    assert!(change.receiving, "the controller switched it on");
    assert_eq!(
        change.sdp.as_deref(),
        Some(SDP),
        "and sent the stream description with it, which is what makes a picture possible"
    );
    assert_eq!(change.destination, Some(("239.21.10.1".to_string(), 5004)));

    // The app cannot show it — and says so, rather than leaving the node
    // claiming this machine is receiving something it is not.
    client.receiver_closed("3f2a");
    until("the node to be told", || {
        hosted
            .node()
            .receiver_states()
            .iter()
            .all(|state| !state.receiving)
    });
}

/// O-03's half of the same loop, from the other direction: an app
/// registers a **sender** — something a controller can route *from* — and a
/// controller enabling it is what starts the transmission.
///
/// The standing-sender shape (M6-07, and `SenderRegistration::controllable`):
/// the sender is advertised before it has sent a packet, described by the
/// SDP it *would* send, and the activation is what makes it real. That is
/// what lets the OBS output appear in a controller's routing grid without
/// OBS already transmitting into a network nobody asked it to.
#[test]
fn a_controller_can_start_and_stop_an_apps_sender() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_sender(
        "program",
        "OBS Program",
        "What OBS is showing on this machine",
        SDP,
        None,
        true,
    );

    until("the sender to reach the node", || {
        hosted.advertised_sender("OBS Program").is_some()
    });
    let id = hosted.advertised_sender("OBS Program").unwrap()["id"]
        .as_str()
        .expect("an id")
        .to_string();

    hosted.patch_sender(
        &id,
        json!({
            "master_enable": true,
            "activation": { "mode": "activate_immediate" },
        }),
    );

    // As with a receiver, the first thing a fresh attachment collects is
    // the node's own view — "not transmitting" — because a resync is how a
    // client that was away catches up. The activation is the one that says
    // otherwise.
    let mut arrived = None;
    until("the activation to reach the app", || {
        if let Some(change) = client.take_sender_change("program") {
            let switched_on = change.transmitting;
            arrived = Some(change);
            return switched_on;
        }
        false
    });
    let change = arrived.expect("an activation");
    assert!(change.transmitting, "the controller switched it on");
    assert_eq!(
        change.destination,
        Some(("239.21.10.1".to_string(), 5004)),
        "and said where it goes, read from the sender's own transport file"
    );

    // A receiver's change must never be collected by the sender half, or an
    // app would act on the wrong resource's state.
    assert!(client.take_change("program").is_none());

    // The app confirms it really reached the wire — the sender-side twin of
    // `receiver_closed`, and what stops the node claiming a stream nobody
    // is sending.
    client.sender_transmitting("program", true);
    until("the node to be told it is on the wire", || {
        hosted
            .node()
            .sender_states()
            .iter()
            .any(|state| state.transmitting)
    });

    hosted.patch_sender(
        &id,
        json!({
            "master_enable": false,
            "activation": { "mode": "activate_immediate" },
        }),
    );
    until("the controller's stop to reach the app", || {
        client
            .take_sender_change("program")
            .is_some_and(|change| !change.transmitting)
    });
    client.sender_transmitting("program", false);
    until("the node to be told it has stopped", || {
        hosted
            .node()
            .sender_states()
            .iter()
            .all(|state| !state.transmitting)
    });
}

/// O-04: one app, two senders, and a controller that means exactly one of
/// them.
///
/// The OBS output registers a video sender and an audio sender under two
/// keys, because IS-04 cannot say "one sender, two flows". A controller
/// disabling the audio one must reach the app **as the audio one** and must
/// not produce a change for the video one — an app that acted on the wrong
/// key would take a program feed off the air for a request about its sound.
#[test]
fn a_sender_that_says_it_is_transmitting_as_it_registers_is_believed() {
    // **The ordering MV-06 found the hard way.** An app that is already
    // sending when it registers says so immediately — ADR 0022's
    // honest-presence rule: a controller connecting later must see the
    // truth rather than a default. Both calls happen in the same breath,
    // and the writer used to take the *report* first, which the service
    // refused ("this attachment did not register a sender under that
    // key") because the resource did not exist yet. The report was then
    // gone, the node kept its own default of not transmitting, and the
    // resync handed the app that default back as desired state — so an app
    // that had been told to send switched itself off a second after
    // starting, with no controller anywhere.
    //
    // The fix is ordering, not retrying: a fact about a resource cannot be
    // filed before the resource. What this test asserts is the end state a
    // controller would see.
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_sender(
        "program",
        "OBS Program",
        "What OBS is showing on this machine",
        SDP,
        None,
        true,
    );
    // No wait in between, deliberately: the race is the point, and a test
    // that waited for the registration first would pass either way.
    client.sender_transmitting("program", true);

    until("the sender to reach the node transmitting", || {
        hosted
            .advertised_sender("OBS Program")
            .is_some_and(|sender| sender["subscription"]["active"] == json!(true))
    });

    // And the app is not talked out of it by its own resync. The node's
    // view is now "transmitting", so nothing that arrives can say
    // otherwise — but a change that *did* would be the bug coming back, so
    // it is asserted rather than assumed.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Some(change) = client.take_sender_change("program") {
            assert!(
                change.transmitting,
                "the app was told to stop transmitting by a resync, with no controller in sight — \
                 which is how a wall that was sending goes dark a second after it starts"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        hosted
            .advertised_sender("OBS Program")
            .is_some_and(|sender| sender["subscription"]["active"] == json!(true)),
        "the node stopped believing the sender was transmitting"
    );
}

#[test]
fn two_senders_of_one_app_are_controlled_separately() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_sender("prog", "OBS — video", "", SDP, None, true);
    client.register_sender("prog-audio", "OBS — audio", "", AUDIO_SDP, None, true);

    until("both senders to reach the node", || {
        hosted.advertised_sender("OBS — video").is_some()
            && hosted.advertised_sender("OBS — audio").is_some()
    });
    let video_id = hosted.advertised_sender("OBS — video").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let audio_id = hosted.advertised_sender("OBS — audio").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(video_id, audio_id, "two keys are two resources");

    // Drain the resync — the node's own view of two senders nobody has
    // routed, which is "not transmitting" for both and is not an event.
    // Accumulated rather than polled destructively: `take` removes what it
    // returns, so a closure that asked for both at once would throw away
    // whichever arrived first.
    let (mut video_seen, mut audio_seen) = (false, false);
    until("the resync to arrive", || {
        video_seen |= client.take_sender_change("prog").is_some();
        audio_seen |= client.take_sender_change("prog-audio").is_some();
        video_seen && audio_seen
    });

    // A controller enables both, then disables the audio one alone.
    for id in [&video_id, &audio_id] {
        hosted.patch_sender(
            id,
            json!({
                "master_enable": true,
                "activation": { "mode": "activate_immediate" },
            }),
        );
    }
    let (mut video_on, mut audio_on) = (false, false);
    until("both activations to reach the app", || {
        video_on |= client
            .take_sender_change("prog")
            .is_some_and(|c| c.transmitting);
        audio_on |= client
            .take_sender_change("prog-audio")
            .is_some_and(|c| c.transmitting);
        video_on && audio_on
    });

    hosted.patch_sender(
        &audio_id,
        json!({
            "master_enable": false,
            "activation": { "mode": "activate_immediate" },
        }),
    );
    let mut audio_off = None;
    until("the audio deactivation to reach the app", || {
        if let Some(change) = client.take_sender_change("prog-audio") {
            let off = !change.transmitting;
            audio_off = Some(change);
            return off;
        }
        false
    });
    assert_eq!(audio_off.expect("a change").key, "prog-audio");
    assert!(
        client.take_sender_change("prog").is_none(),
        "the video sender must not be told anything about a request for the audio one"
    );
}

/// An ask the service refuses must cost one request, not one per
/// microsecond for ever.
///
/// Found by O-04's acceptance rather than by reasoning: a plugin that
/// removed a resource conditionally could ask about a key the service had
/// never been told of, the refusal left the request queued, and the writer
/// thread asked again immediately — sixteen thousand loopback sockets in
/// TIME_WAIT inside a couple of minutes, after which nothing on the machine
/// could dial anything. A refusal is an answer; the retry has to stop.
#[test]
fn a_refused_ask_is_answered_once_and_not_retried_for_ever() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the receiver to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });

    let before = hosted.requests();
    // A *report* about a key this attachment does not own. This is the one
    // an app reaches by accident: it reports that an essence stopped
    // sending just after taking that essence off the node, and the service
    // refuses because there is nothing of ours under that key any more.
    client.sender_transmitting("never-registered", false);
    client.receiver_closed("also-never-registered");
    client.remove("gone-already");
    // Long enough that a spinning writer would make thousands of requests:
    // each one is a loopback round trip of well under a millisecond.
    std::thread::sleep(Duration::from_millis(400));
    let after = hosted.requests();

    assert!(
        after - before < 20,
        "the writer made {} requests for three refused asks — it is spinning",
        after - before
    );
    // …and the app is still working: a refusal about one resource must not
    // cost it the others.
    assert!(hosted.advertised_receiver("Camera 4").is_some());
}

/// R-52: the service parks only so many long polls at once and answers the
/// rest straight away with nothing. The app that gets that answer must not
/// ask again straight away: on prawnstar one app past the cap asked ~10,000
/// times a second, and the TIME_WAIT it left took every ephemeral port on
/// the machine — ssh, the engine's own polls of the converters, everything.
#[test]
fn an_app_the_service_will_not_park_does_not_spin() {
    // Short patience, so the polls parked below give their threads back
    // soon after the test is done with them.
    let patience = Duration::from_secs(4);
    let hosted = Hosted::with_service(|node| {
        Service::with_timing(node, lunalux_node_service::DEFAULT_LEASE, patience)
    });
    // Every parking place taken, by apps that are listening.
    for listener in 0..lunalux_node_service::DEFAULT_MAX_WAITERS {
        let attached = hosted.service.respond(
            "POST",
            &wire::url(wire::ATTACH, ""),
            Some(&json!({ "app": "lunalux-wall", "instance": listener.to_string() }).to_string()),
        );
        let token = attached.body["token"]
            .as_str()
            .expect("a token")
            .to_string();
        let service = Arc::clone(&hosted.service);
        std::thread::spawn(move || {
            service.respond(
                "GET",
                &wire::url(wire::CHANGES, &format!("token={token}&wait=4")),
                None,
            )
        });
    }
    std::thread::sleep(Duration::from_millis(300));

    let before = hosted.requests();
    let client = obs(hosted.port);
    // Long enough that a spinning poller would make thousands of requests.
    std::thread::sleep(Duration::from_millis(1500));
    let after = hosted.requests();
    drop(client);

    assert!(
        after - before < 20,
        "an app the service would not park made {} requests in 1.5 s — it is spinning",
        after - before
    );
}

/// N-01 §6, and the acceptance line that matters most to a stranger: with
/// no service on this machine, the app still works and says plainly that it
/// has no NMOS presence. Never a crash, never a hang.
#[test]
fn with_no_service_there_is_no_presence_and_nothing_blocks() {
    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };

    let started = Instant::now();
    let client = obs(free);
    client.register_receiver("3f2a", "Camera 4", "", None);
    client.register_receiver("3f2b", "Camera 5", "", None);
    assert_eq!(client.take_change("3f2a"), None);
    client.receiver_closed("3f2a");
    client.remove("3f2b");
    let presence = client.presence();
    drop(client);
    let spent = started.elapsed();

    assert!(!presence.attached);
    assert!(presence.note.contains("not available"), "{}", presence.note);
    assert!(presence.note.contains("LunaLux"), "{}", presence.note);
    assert!(!presence.note.contains("Bench"), "R-41: {}", presence.note);
    assert!(
        presence.note.contains("works either way"),
        "the manual path is first-class and has to be said so: {}",
        presence.note
    );
    assert!(
        spent < Duration::from_secs(3),
        "an app must not wait on a service that is not there: {spent:?}"
    );
}

/// OBS-12: an app is told which build hosts the node, over the wire, so it
/// can show that beside its own version — and a host that never said
/// (a Bench older than the `version` line) is "unknown", not a failure.
#[test]
fn an_app_is_told_which_build_hosts_the_node() {
    let hosted = Hosted::with_service(|node| {
        let service = Service::new(node);
        service.set_host_version("v0.3.0-144-gd6fddb4");
        service
    });
    let client = obs(hosted.port);
    until("the app to attach", || client.presence().attached);
    assert_eq!(
        client.presence().host_version.as_deref(),
        Some("v0.3.0-144-gd6fddb4")
    );
    drop(client);
    hosted.close();

    let silent = Hosted::start();
    let client = obs(silent.port);
    until("the app to attach", || client.presence().attached);
    assert_eq!(client.presence().host_version, None);
    drop(client);
    silent.close();

    // Not attached at all: no version, whatever was heard before.
    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };
    assert_eq!(obs(free).presence().host_version, None);
}

/// N-18: an app tells the node which build it is, over the wire, and the
/// host reads it per attachment — the plugin's own build and the library it
/// linked, or nothing at all from an app that did not say.
#[test]
fn the_node_is_told_which_build_each_app_is() {
    let hosted = Hosted::start();
    let plugin = Client::attach_as(
        "lunalux-obs",
        "1",
        Build {
            version: Some("v0.3.1-12-gabc1234".into()),
            library: Some("v0.3.1-40-gdef5678".into()),
        },
        hosted.port,
    );
    let silent = Client::attach("some-other-app", "1", hosted.port);
    until("both apps to attach", || {
        plugin.presence().attached && silent.presence().attached
    });

    let mut builds: Vec<_> = hosted
        .service
        .attachments()
        .into_iter()
        .map(|a| (a.app, a.version, a.library))
        .collect();
    builds.sort();
    assert_eq!(
        builds,
        vec![
            (
                "lunalux-obs".to_string(),
                Some("v0.3.1-12-gabc1234".to_string()),
                Some("v0.3.1-40-gdef5678".to_string())
            ),
            ("some-other-app".to_string(), None, None),
        ]
    );
    drop(plugin);
    drop(silent);
    hosted.close();
}

/// The service that arrives late: an app started before Bench puts itself
/// on the node as soon as there is a node to be on, with no help from the
/// person using it.
#[test]
fn a_service_that_starts_later_picks_up_what_is_already_there() {
    // Take a port, hold it so the client cannot attach yet, then hand it to
    // the service — the same port the client has been failing to reach.
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let client = obs(port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    assert!(!client.presence().attached, "there is nothing there yet");

    let hosted = Hosted::with_service(Service::new);
    // The real one is on a different port; move the client to it by
    // attaching a second client the same way a relaunch would. (The port a
    // client dials is fixed for its life — it comes from the settings file
    // both processes share.)
    drop(client);
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node once there is one", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    assert!(client.presence().attached);
}

/// Two applications on one machine, which is the case a namespace exists
/// for: neither can touch the other's resources, and both are on the same
/// node.
#[test]
fn two_apps_share_the_node_without_colliding() {
    let hosted = Hosted::start();
    let obs_client = obs(hosted.port);
    let other = Client::attach("some-other-app", "1", hosted.port);

    // The same key from two different apps is two different resources.
    obs_client.register_receiver("main", "OBS Main", "", None);
    other.register_receiver("main", "Other Main", "", None);

    until("both to reach the node", || hosted.advertised().len() == 2);
    let labels: Vec<String> = hosted
        .advertised()
        .iter()
        .map(|receiver| receiver["label"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(labels.contains(&named("OBS Main")), "{labels:?}");
    assert!(labels.contains(&named("Other Main")), "{labels:?}");

    // One quitting takes its own with it and leaves the other's alone.
    drop(other);
    until("the other app's resource to go", || {
        hosted.advertised().len() == 1
    });
    assert_eq!(
        hosted.advertised()[0]["label"],
        named("OBS Main"),
        "an app's departure is not another app's problem"
    );
}

/// The registration path costs the app nothing it can feel: a source is
/// created on OBS's UI thread, and the call it makes must return in
/// microseconds whatever the service is doing.
#[test]
fn registering_never_waits_on_the_service() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    let started = Instant::now();
    for index in 0..50 {
        client.register_receiver(
            &format!("key-{index}"),
            &format!("Source {index}"),
            "",
            None,
        );
    }
    let spent = started.elapsed();
    assert!(
        spent < Duration::from_millis(50),
        "fifty registrations took {spent:?} — something is blocking on the network"
    );
    until("all fifty to reach the node", || {
        hosted.advertised().len() == 50
    });
    assert_eq!(wire::PREFIX, "/node-service/v1", "the versioned prefix");
}

/// **The PTP control channel** (ADR 0030 §6, §8): a page — or a person
/// with `curl` — can ask this machine what its clock is doing, over the
/// node service's ordinary HTTP, without attaching or taking a lease.
///
/// Off is the shipped state, and off must still be an *answer*: "PTP is
/// not on here" is exactly what a diagnostics page needs to show, and it
/// is a different thing from the route not existing.
#[test]
fn the_machine_answers_what_its_clock_is_doing() {
    let hosted = Hosted::start();
    let (status, body) = raw_get(hosted.port, &format!("{}/ptp", wire::PREFIX));

    assert_eq!(status, 200, "the clock is readable without a lease");
    assert_eq!(body["enabled"], json!(false));
    assert_eq!(body["running"], json!(false));
    assert_eq!(body["locked"], json!(false));
    assert_eq!(body["state"], json!("off"));
    // Displayed, never chosen (ADR 0030 §4) — and **unknown** while
    // nothing is running, because the mechanism is a property of the
    // socket a follower opened and there is no follower. Answering
    // "software" here would be this host guessing at its own hardware
    // (PTP-06: a Linux box with a PHC gets hardware, and a page must not
    // pre-announce either answer).
    assert_eq!(body["mechanism"], json!("unknown"));
    assert_eq!(body["timestamp_note"], Value::Null);
    assert_eq!(body["reconcile_ns"], Value::Null);
    // Nothing is claimed about a clock that is not running — an offset or
    // a grandmaster here would be a number with nothing behind it.
    assert_eq!(body["offset_ns"], Value::Null);
    assert_eq!(body["grandmaster"], Value::Null);
    assert_eq!(body["region"], Value::Null);
    // PTP-08: no follower, no wake-ups to count — but the limit is
    // always there for an automation system to compare against.
    assert_eq!(body["empty_wakes_per_s"], Value::Null);
    assert_eq!(
        body["empty_wakes_limit"],
        json!(lunalux_ptp::service::EMPTY_WAKES_LIMIT_PER_S)
    );
    // PTP-09: no follower, no lock to have lost.
    assert_eq!(body["lock_losses_last_hour"], Value::Null);
    assert_eq!(body["last_lock_loss"], Value::Null);
    assert_eq!(body["domain"], json!(127), "the SMPTE ST 2059-2 default");
}

/// The subsystem the host switches, reported back the way an operator set
/// it — and still not running, because nothing armed it.
#[test]
fn the_clocks_settings_are_the_hosts_to_switch() {
    let hosted = Hosted::start();
    hosted.service.ptp().apply(
        &lunalux_node_service::PtpSettings {
            enabled: true,
            interface: Some("en5".into()),
            domain: 42,
        },
        None,
    );

    let (status, body) = raw_get(hosted.port, &format!("{}/ptp", wire::PREFIX));
    assert_eq!(status, 200);
    assert_eq!(body["enabled"], json!(true));
    assert_eq!(body["interface"], json!("en5"));
    assert_eq!(body["domain"], json!(42));
    // Enabled and not running always carries its reason, never a silence.
    assert_eq!(body["running"], json!(false));
    assert!(body["note"].as_str().is_some_and(|n| !n.is_empty()));
}

/// A route that exists asked for the wrong way is a 405, not a 404 — the
/// difference between "this service has moved on" and "you typed POST".
#[test]
fn the_clock_route_is_a_read() {
    let hosted = Hosted::start();
    let answer = hosted
        .service
        .respond("POST", &format!("{}/ptp", wire::PREFIX), Some("{}"));
    assert_eq!(answer.status, 405);
    let answer = hosted
        .service
        .respond("GET", &format!("{}/clock", wire::PREFIX), None);
    assert_eq!(answer.status, 404);
}

/// One bare `GET`, for the routes a client does not speak — the shape a
/// diagnostics page or a person with `curl` uses.
fn raw_get(port: u16, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the host is listening");
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .expect("write the request");
    let mut text = String::new();
    stream.read_to_string(&mut text).expect("read the answer");
    let (head, body) = text.split_once("\r\n\r\n").expect("a complete response");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

/// **The cross-domain scanner's endpoint** (ADR 0030 §9): a person who
/// does not know their domain can ask this machine what is announcing,
/// over the node service's ordinary HTTP and without a lease.
///
/// On a host that runs no PTP service there is nothing to listen with,
/// and saying so is the answer — an empty list would read as "no
/// grandmasters on this network", which is a different and much more
/// misleading thing.
#[test]
fn the_machine_can_be_asked_what_is_announcing() {
    let hosted = Hosted::start();
    let (status, body) = raw_get(hosted.port, &format!("{}/ptp-scan", wire::PREFIX));

    assert_eq!(status, 400, "an unarmed host cannot scan and must say so");
    let said = body["error"].as_str().unwrap_or_default();
    assert!(!said.is_empty(), "a refusal with no sentence in it");
    assert!(
        !wire::says_attach_again(&body),
        "a host that cannot scan is not a host asking for another attach"
    );
}

/// The scan is a read, and it lives at a single path segment like every
/// other route here — `ptp-scan`, not a nested `ptp/scan`.
#[test]
fn the_scan_route_is_a_read_at_one_segment() {
    let hosted = Hosted::start();
    let answer = hosted
        .service
        .respond("POST", &format!("{}/ptp-scan", wire::PREFIX), Some("{}"));
    assert_eq!(answer.status, 405);
    // The nested spelling is not a route, and must 404 rather than
    // quietly becoming one.
    let answer = hosted
        .service
        .respond("GET", &format!("{}/ptp/scan", wire::PREFIX), None);
    assert_eq!(answer.status, 404);
}

/// A LunaLux from before the node service (v0.2.4 and older), as the
/// loopback port sees it: a web server that answers every request, and
/// answers a route it does not have with `404 not found` in plain text —
/// not the node service's JSON. `/api/status` carries its version, which
/// every Bench has served since R-02.
///
/// With no version, it is instead something that is not a Bench at all:
/// the same 404 for everything, `/api/status` included.
struct OldBench {
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OldBench {
    fn start(version: &str) -> OldBench {
        OldBench::serving(Some(version.to_string()))
    }

    fn stranger() -> OldBench {
        OldBench::serving(None)
    }

    fn serving(version: Option<String>) -> OldBench {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut head = [0u8; 4096];
                    let read = stream.read(&mut head).unwrap_or(0);
                    let request = String::from_utf8_lossy(&head[..read]).to_string();
                    let (status, body) = match &version {
                        Some(version) if request.starts_with("GET /api/status ") => {
                            ("200 OK", format!(r#"{{"version":"{version}"}}"#))
                        }
                        _ => ("404 Not Found", "not found".to_string()),
                    };
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
            })
        };
        OldBench {
            port,
            stop,
            thread: Some(thread),
        }
    }

    /// Quit it, and give the port back.
    fn quit(mut self) -> u16 {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.port
    }
}

impl Drop for OldBench {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn until_note(client: &Client, what: &str, has: &str) -> String {
    let mut last = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        last = client.presence().note;
        if last.contains(has) {
            return last;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("waited five seconds for {what}; the note said:\n{last}");
}

/// OBS-08 finding 3: a Bench *was* running — one too old to host the node
/// — and the panel said Bench was not running. The note now names the
/// release that is there and says what to do about it.
#[test]
fn an_old_bench_is_named_as_too_old_rather_than_not_running() {
    let old = OldBench::start("v0.2.4");
    let client = obs(old.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    let note = until_note(&client, "the old Bench to be recognised", "too old");
    assert!(!client.presence().attached);
    assert!(note.contains("v0.2.4"), "the version is named: {note}");
    assert!(note.contains("Update LunaLux"), "{note}");
    assert!(!note.contains("not running"), "it is running: {note}");
    assert!(note.contains("works either way"), "{note}");
}

/// Nothing on the port at all is still said the way it always was.
#[test]
fn nothing_on_the_port_is_said_as_bench_not_running() {
    let port = OldBench::stranger().quit();
    let client = obs(port);
    let note = until_note(&client, "the first attempt", "not running");
    assert!(note.contains("not available"), "{note}");
}

/// Something that is not a Bench on Bench's port: a different fix again,
/// and the note says which port.
#[test]
fn a_stranger_on_the_port_is_not_called_a_bench() {
    let stranger = OldBench::stranger();
    let client = obs(stranger.port);
    let note = until_note(&client, "the stranger to be recognised", "Another program");
    assert!(note.contains(&stranger.port.to_string()), "{note}");
    assert!(!note.contains("too old"), "{note}");
}

/// OBS-08 finding 2, on one client: OBS loads while an old Bench holds the
/// port, the old Bench is quit, the current one starts **on the same port**
/// — and the source is on the node with no OBS restart. The client that
/// attaches is the one that failed; nothing is re-created.
#[test]
fn the_same_client_attaches_when_a_current_bench_replaces_an_old_one() {
    let old = OldBench::start("v0.2.4");
    let client = obs(old.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until_note(&client, "the old Bench to be recognised", "too old");

    let port = old.quit();
    let hosted = Hosted::on_port(port, Service::new);
    until("the same client to reach the new Bench's node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    assert!(client.presence().attached);
}

/// Bench quit and started again on the same port, with the app running
/// throughout: the source is back on the node with no help, and the note
/// said "not running" in between.
#[test]
fn the_same_client_comes_back_after_bench_restarts() {
    let quick =
        |node| Service::with_timing(node, Duration::from_secs(30), Duration::from_millis(200));
    let first = Hosted::with_service(quick);
    let port = first.port;
    let client = obs(port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the first Bench", || {
        first.advertised_receiver("Camera 4").is_some()
    });

    // Quit: the port closes.
    first.close();
    until_note(&client, "the client to notice Bench quit", "not running");

    let second = Hosted::on_port(port, quick);
    until("the same client to reach the restarted Bench", || {
        second.advertised_receiver("Camera 4").is_some()
    });
    assert!(client.presence().attached);
}

/// N-07 — ADR 0022 addendum §2: **a restart of the host does not change
/// what is on air.** The OBS-08 finding this answers: a Bench quit and
/// restart brought every source back on the node — and unrouted, because
/// the node came back with every receiver inactive, the resync said "not
/// receiving", and the source obeyed. On air went black on every Bench
/// update.
///
/// Now the node remembers what a controller had routed, and the same
/// client, re-attaching to the restarted host, resyncs to the same route.
#[test]
fn a_routed_source_is_still_routed_after_bench_restarts() {
    let dir = std::env::temp_dir().join(format!("lunalux-n07-loopback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state = dir.join(lunalux_nmos_node::STATE_FILE_NAME);
    let quick =
        |node| Service::with_timing(node, Duration::from_secs(30), Duration::from_millis(200));

    let first = Hosted::stateful(0, &state, quick);
    let port = first.port;
    let client = obs(port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the first Bench", || {
        first.advertised_receiver("Camera 4").is_some()
    });
    let id = first.advertised_receiver("Camera 4").unwrap()["id"]
        .as_str()
        .expect("an id")
        .to_string();
    first.patch(
        &id,
        json!({
            "sender_id": "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        }),
    );
    until("the route to reach the source", || {
        client
            .take_change("3f2a")
            .is_some_and(|change| change.receiving)
    });

    // Bench quits — an update, a crash — and a new one starts on the same
    // port over the same state files.
    first.close();
    until_note(&client, "the client to notice Bench quit", "not running");
    let second = Hosted::stateful(port, &state, quick);

    // The same client re-attaches, re-registers and resyncs by itself. What
    // it hears must be the route it had — never "not receiving".
    let mut heard = Vec::new();
    until("the source to resync to the route it had", || {
        if let Some(change) = client.take_change("3f2a") {
            heard.push(change.receiving);
            return change.receiving;
        }
        false
    });
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
    let routed = second
        .node()
        .receiver_states()
        .into_iter()
        .find(|state| state.label == named("Camera 4"))
        .expect("the source is on the restarted node");
    assert!(routed.receiving);
    assert_eq!(routed.sdp.as_deref(), Some(SDP), "the same stream");
    assert_eq!(routed.destination, Some(("239.21.10.1".to_string(), 5004)));
    assert_eq!(
        second.advertised_receiver("Camera 4").unwrap()["id"],
        id.as_str(),
        "the same receiver"
    );
    assert_eq!(
        second.advertised_receiver("Camera 4").unwrap()["subscription"]["sender_id"],
        "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
        "subscribed to the same sender"
    );
    second.close();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Routes the source registered as "Camera 4" on `hosted`, as a controller
/// does, and waits for the source to hear it. Returns its receiver id.
fn route_camera_4(hosted: &Hosted, client: &Client) -> String {
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let id = hosted.advertised_receiver("Camera 4").unwrap()["id"]
        .as_str()
        .expect("an id")
        .to_string();
    hosted.patch(
        &id,
        json!({
            "sender_id": "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        }),
    );
    until("the route to reach the source", || {
        client
            .take_change("3f2a")
            .is_some_and(|change| change.receiving)
    });
    id
}

/// Waits for the first thing `client` hears about "3f2a" that says
/// receiving, and returns everything it heard on the way.
fn heard_until_receiving(hosted: &Hosted, client: &Client) -> Vec<bool> {
    let mut heard = Vec::new();
    until("the source to hear the route it had", || {
        // The host's own timer, as Bench's reconcile tick runs it: anything
        // come due goes to whoever owns the resource.
        hosted.tick();
        if let Some(change) = client.take_change("3f2a") {
            heard.push(change.receiving);
            return change.receiving;
        }
        false
    });
    heard
}

/// N-08 — ADR 0022 addendum §3: **a client restart does not change what
/// is on air.** OBS quits cleanly (its client detaches), OBS opens again,
/// and the same source registers the same key: it is routed where it was,
/// and is never told to stop on the way.
///
/// Before N-08 a detach *removed* the source's receiver, removal forgot the
/// route (N-07's rule), and the source came back unrouted.
#[test]
fn a_routed_source_is_still_routed_after_obs_quits_and_opens_again() {
    let hosted = Hosted::start();
    let id = {
        let client = obs(hosted.port);
        client.register_receiver("3f2a", "Camera 4", "", None);
        route_camera_4(&hosted, &client)
        // …dropped here: OBS quits, and its client detaches.
    };
    until("the source to leave the node", || {
        hosted.advertised().is_empty()
    });

    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    let heard = heard_until_receiving(&hosted, &client);
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
    let routed = hosted
        .node()
        .receiver_states()
        .into_iter()
        .find(|state| state.label == named("Camera 4"))
        .expect("the source is back on the node");
    assert!(routed.receiving);
    assert_eq!(routed.sdp.as_deref(), Some(SDP), "the same stream");
    let advertised = hosted.advertised_receiver("Camera 4").unwrap();
    assert_eq!(advertised["id"], id.as_str(), "the same receiver");
    assert_eq!(
        advertised["subscription"]["sender_id"], "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
        "subscribed to the same sender"
    );
}

/// MV-10: an app that crashed and was opened again **inside its old
/// lease** — the old attachment is still there, nothing has swept it —
/// takes its keys over (newest registrant wins) and is routed where it
/// was. A wall killed and reopened within thirty seconds came back with
/// every tile empty while the node still said they were routed.
#[test]
fn a_routed_source_is_still_routed_when_its_app_returns_inside_the_old_lease() {
    let hosted = Hosted::start();
    let crashed = obs(hosted.port);
    crashed.register_receiver("3f2a", "Camera 4", "", None);
    route_camera_4(&hosted, &crashed);
    // The crash: nothing detaches. Forgotten rather than dropped, because
    // dropping is a clean quit.
    std::mem::forget(crashed);

    // Registered after the attachment's first resync, as a wall does —
    // its tiles are registered once its layout is read, a moment after it
    // attached — so the resync cannot be what carries the route back.
    let client = obs(hosted.port);
    until("the app to attach", || client.presence().attached);
    std::thread::sleep(Duration::from_millis(300));
    client.register_receiver("3f2a", "Camera 4", "", None);
    let heard = heard_until_receiving(&hosted, &client);
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
}

/// The crash: OBS is killed, nothing detaches, the lease runs out and the
/// source goes off the node. A lapse says nothing about what the operator
/// wanted, so it is *leaving*: when the source registers again, it is
/// routed where it was.
#[test]
fn a_routed_source_is_still_routed_after_its_lease_lapses() {
    // A lease already over, so the sweep below finds this client lapsed —
    // what a host's timer finds thirty seconds after a `kill -9`. The
    // client is still alive, so it attaches again and re-registers: the
    // same thing a relaunched OBS does.
    let hosted = Hosted::with_service(|node| {
        Service::with_timing(node, Duration::from_millis(0), Duration::from_millis(50))
    });
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    route_camera_4(&hosted, &client);

    let notes = hosted.service.sweep();
    assert!(!notes.is_empty(), "the sweep found the lapsed client");

    let heard = heard_until_receiving(&hosted, &client);
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
    assert!(hosted
        .node()
        .receiver_states()
        .iter()
        .any(|state| state.label == named("Camera 4") && state.receiving));
}

/// The other half of the ruling: only an explicit **removal** forgets. The
/// operator deletes the source (or switches it to its hand-set SDP), and
/// the same key registered again comes back unrouted.
#[test]
fn a_removed_source_comes_back_unrouted() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    route_camera_4(&hosted, &client);

    client.remove("3f2a");
    until("the source to leave the node", || {
        hosted.advertised().is_empty()
    });
    drop(client);

    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to come back", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    // Long enough for a restored route to have been handed over, had there
    // been one: a registration, a resync and several host ticks.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        hosted.tick();
        if let Some(change) = client.take_change("3f2a") {
            assert!(!change.receiving, "a removed source was re-routed");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(hosted
        .node()
        .receiver_states()
        .iter()
        .all(|state| !state.receiving));
}

/// OBS closes a scene collection it may open again: the app is still
/// running, and puts the source away *as leaving*. Opening the collection
/// again registers the same key on the same client, and the host hands it
/// back the route it had — N-07's path, with no controller action.
#[test]
fn a_source_put_away_and_brought_back_is_routed_where_it_was() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    route_camera_4(&hosted, &client);

    client.leave("3f2a");
    until("the source to leave the node", || {
        hosted.advertised().is_empty()
    });

    client.register_receiver("3f2a", "Camera 4", "", None);
    let heard = heard_until_receiving(&hosted, &client);
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
}

/// The operator deletes a source and quits OBS straight away. The removal
/// is said before the detach, so the deleted source is forgotten rather
/// than kept by the quit.
#[test]
fn a_source_deleted_just_before_quitting_is_still_forgotten() {
    let hosted = Hosted::start();
    {
        let client = obs(hosted.port);
        client.register_receiver("3f2a", "Camera 4", "", None);
        route_camera_4(&hosted, &client);
        client.remove("3f2a");
        // …and dropped in the same breath: OBS quits.
    }
    until("the source to leave the node", || {
        hosted.advertised().is_empty()
    });

    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to come back", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        hosted.tick();
        if let Some(change) = client.take_change("3f2a") {
            assert!(!change.receiving, "a deleted source was re-routed");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The output's half: a sender a controller started, and an app that
/// quits. The same sender next launch is started again — what a hardware
/// sender does through a power cycle.
#[test]
fn a_started_sender_is_started_again_after_its_app_quits_and_returns() {
    let hosted = Hosted::start();
    {
        let client = obs(hosted.port);
        client.register_sender("program", "Program", "", SDP, None, true);
        until("the sender to reach the node", || {
            hosted.advertised_sender("Program").is_some()
        });
        let id = hosted.advertised_sender("Program").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        hosted.patch_sender(
            &id,
            json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } }),
        );
        until("the start to reach the app", || {
            client
                .take_sender_change("program")
                .is_some_and(|change| change.transmitting)
        });
    }
    until("the sender to leave the node", || {
        hosted.advertised_sender("Program").is_none()
    });

    let client = obs(hosted.port);
    client.register_sender("program", "Program", "", SDP, None, true);
    until("the app to be told to start again", || {
        hosted.tick();
        client
            .take_sender_change("program")
            .is_some_and(|change| change.transmitting)
    });
}

/// OBS's own order, which the tests above do not have: the plugin attaches
/// when OBS loads it, and its sources register a second later, when the
/// scene collection loads — after the attachment's first resync has already
/// happened with nothing in it.
#[test]
fn a_source_that_registers_after_its_app_attached_still_gets_its_route_back() {
    let hosted = Hosted::start();
    {
        let client = obs(hosted.port);
        client.register_receiver("3f2a", "Camera 4", "", None);
        route_camera_4(&hosted, &client);
    }
    until("the source to leave the node", || {
        hosted.advertised().is_empty()
    });

    let client = obs(hosted.port);
    until("OBS to attach", || client.presence().attached);
    std::thread::sleep(Duration::from_millis(300));
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to come back", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    // What the real Bench does between the registration and its own tick:
    // something else reads the node — its page, its advertiser, a
    // controller's GET — and `Node::respond` hands that reader the restored
    // route along with its answer. The first real-OBS run lost the route
    // exactly here; the source must not depend on who asks first.
    let _ = hosted.node().respond("GET", "/x-nmos/node/v1.3/self", None);
    let heard = heard_until_receiving(&hosted, &client);
    assert!(
        heard.iter().all(|receiving| *receiving),
        "the source was never told to stop: {heard:?}"
    );
}

/// N-09: a **scheduled** route reaches the source even if the service
/// itself reads the node as it comes due.
///
/// The node carries out a due activation for whoever reads it first, and
/// an attach reads the node's own label to tell the app where it landed.
/// Before N-09 that read took the route and dropped it: the node said the
/// source was routed and the source was never told. The host's own timer
/// must be the one that hands it over.
#[test]
fn a_scheduled_route_reaches_the_source_even_if_another_app_attaches_as_it_comes_due() {
    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let id = hosted.advertised_receiver("Camera 4").unwrap()["id"]
        .as_str()
        .expect("an id")
        .to_string();

    // "In zero seconds": due the moment it is accepted.
    hosted.patch(
        &id,
        json!({
            "sender_id": "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_scheduled_relative", "requested_time": "0:0" },
        }),
    );

    // Another app attaches before the host's timer runs.
    let other = Client::attach("some-other-app", "1", hosted.port);
    until("the other app to attach", || other.presence().attached);

    let heard = heard_until_receiving(&hosted, &client);
    assert_eq!(heard.last(), Some(&true), "{heard:?}");
}

/// N-13: what a receiver is getting reaches the node service by itself,
/// once a second, from nothing but the counters the app feeds its client —
/// and a receiver whose frames stop reads **no signal** from its own
/// report, two seconds after its last frame, with nobody asking the sender.
#[test]
fn a_receivers_own_report_says_when_its_frames_stop() {
    use lunalux_node_service::Counters;

    let hosted = Hosted::start();
    let client = obs(hosted.port);
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        hosted.advertised_receiver("Camera 4").is_some()
    });
    let key = "lunalux-obs:3f2a";

    // A frame tick's worth of feeding: 60 frames a second.
    let mut frames = 0u64;
    let feed = |frames: u64| {
        client.receiver_counters(
            "3f2a",
            Some(Counters {
                payload_bytes: frames * 4_000_000,
                packets: frames * 4_000,
                frames,
                packets_lost: 0,
                frames_damaged: 0,
                raster_mismatch: None,
                two_senders: None,
                picture: None,
            }),
        )
    };
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1_500) {
        frames += 1;
        feed(frames);
        std::thread::sleep(Duration::from_millis(16));
    }
    until("a report to arrive with a rate in it", || {
        hosted
            .service
            .receiver_report(key)
            .is_some_and(|report| report.frames_per_s > 30.0)
    });
    let report = hosted.service.receiver_report(key).expect("reported");
    assert_eq!(report.signal(), Some(true), "{report:?}");
    assert!(report.bytes_per_s > 1e8, "{report:?}");

    // The sender is killed: the counters stop, and the app keeps ticking.
    let stopped = Instant::now();
    let mut no_signal_after = None;
    while stopped.elapsed() < Duration::from_secs(5) {
        feed(frames);
        if hosted
            .service
            .receiver_report(key)
            .is_some_and(|report| report.signal() == Some(false))
        {
            no_signal_after = Some(stopped.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    let after = no_signal_after.expect("the report never said no signal");
    assert!(
        after <= Duration::from_millis(2_300),
        "no signal took {after:?} from the last frame"
    );

    // Off the node, and what it said goes with it.
    client.remove("3f2a");
    until("the report to be forgotten", || {
        hosted.service.receiver_report(key).is_none()
    });
}

/// A report about a key the app does not own is not filed, and does not
/// cost the reports beside it.
#[test]
fn a_report_is_filed_only_for_the_apps_own_receivers() {
    let hosted = Hosted::start();
    let token = {
        let (status, body) = raw_post(
            hosted.port,
            wire::ATTACH,
            json!({ "app": "lunalux-obs", "instance": "1" }),
        );
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let (status, _) = raw_post(
        hosted.port,
        wire::RECEIVER,
        json!({ "token": token, "key": "mine", "label": "Mine" }),
    );
    assert_eq!(status, 200);
    let (status, body) = raw_post(
        hosted.port,
        wire::RECEIVER_REPORT,
        json!({ "token": token, "reports": [
            { "key": "mine", "listening_ms": 5000, "last_frame_age_ms": 20, "frames_per_s": 50.0 },
            { "key": "yours", "listening_ms": 5000, "last_frame_age_ms": 20 },
        ]}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["filed"], 1);
    assert_eq!(body["not_ours"], json!(["yours"]));
    let report = hosted
        .service
        .receiver_report("lunalux-obs:mine")
        .expect("filed");
    assert_eq!(report.signal(), Some(true));
    assert_eq!(hosted.service.receiver_reports().len(), 1);
}

fn raw_post(port: u16, route: &str, body: Value) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let body = body.to_string();
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        wire::url(route, ""),
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("read");
    let (head, json) = reply.split_once("\r\n\r\n").expect("http");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status");
    (status, serde_json::from_str(json).unwrap_or(Value::Null))
}

/// ADR 0037 (N-29): an app asks the machine for a sender's group and for
/// who has a group, over the real door, with no lease — and the host's
/// network view answers. Without one, it says the network was not checked
/// rather than inventing a group.
#[test]
fn a_new_sender_is_offered_a_group_and_a_taken_one_is_named() {
    use lunalux_node_service::{groups, GroupCheck, GroupOracle, GroupSuggestion};
    use std::net::SocketAddrV4;

    struct TheBrainHasOne;
    impl GroupOracle for TheBrainHasOne {
        fn suggest(&self, for_sender: &str, count: usize) -> Result<GroupSuggestion, String> {
            assert_eq!(for_sender, "prawnstar · Pattern 3");
            Ok(GroupSuggestion {
                groups: (0..count as u8)
                    .map(|n| SocketAddrV4::new([239, 21, 10, 3 + n].into(), 5004))
                    .collect(),
                pool: "239.21.10.1–239.21.10.254 port 5004".into(),
            })
        }
        fn check(&self, group: SocketAddrV4, _for_sender: &str) -> GroupCheck {
            let taken = group.ip().octets() == [239, 21, 12, 1];
            GroupCheck {
                group,
                in_use_by: if taken {
                    vec!["the-brain · Pattern 1".into()]
                } else {
                    Vec::new()
                },
                reserved: None,
                unchecked: None,
            }
        }
    }

    let blind = Hosted::start();
    let why = groups::suggest(blind.port, "x", 1).unwrap_err();
    assert!(why.contains("cannot see the network"), "{why}");

    let hosted = Hosted::with_service(|node| {
        let service = Service::new(node);
        service.answer_groups(TheBrainHasOne);
        service
    });
    let offered = groups::suggest(hosted.port, "prawnstar · Pattern 3", 2).unwrap();
    assert_eq!(
        offered.groups,
        vec![
            "239.21.10.3:5004".parse().unwrap(),
            "239.21.10.4:5004".parse().unwrap()
        ]
    );
    let taken = groups::check(
        hosted.port,
        "239.21.12.1:5021".parse().unwrap(),
        "prawnstar · Pattern 3",
    )
    .unwrap();
    assert!(!taken.is_free());
    assert_eq!(
        taken.sentence(),
        "239.21.12.1 is in use by the-brain · Pattern 1."
    );

    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let nobody = groups::check(closed, "239.21.10.3:5004".parse().unwrap(), "x").unwrap_err();
    assert!(nobody.contains("not running"), "{nobody}");
}
