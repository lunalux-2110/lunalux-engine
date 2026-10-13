//! An application joins this machine's node, through the tool that hosts
//! it.
//!
//! `lunalux-node-service` has its own end-to-end tests against a toy host
//! (`crates/lunalux-node-service/tests/loopback.rs`). This one is about
//! **Bench being the host** (ADR 0022): the routes really are on the page's
//! loopback server under the versioned prefix, a long poll parked there
//! does not stop the page answering, an activation is routed to the
//! application that registered the resource, and a lease that runs out is
//! swept by the timer Bench already had. Every receiver on the node is an
//! application's since V-06: Bench declares none of its own.
//!
//! The client here is the real one — the same code the OBS plugin runs
//! through `lunalux-ffi` — so what is being tested is the seam, not a
//! stand-in for it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_bench::app::App;
use lunalux_config::Config;
use lunalux_node_service::{wire, Build, Client};

mod support;
use support::serve_for_test;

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

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-node-service-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    dir
}

/// Bench with nothing else going on: no device, no results worth keeping,
/// and its own settings file so this never reads the developer's.
fn bench(name: &str) -> (Arc<App>, String, std::path::PathBuf) {
    let dir = scratch(name);
    let mut config = Config::default();
    config.bench.results = dir.join("results");
    let app = App::new(config, dir.join("config.toml"));
    let page = serve_for_test(&app);
    (app, page, dir)
}

fn port_of(page: &str) -> u16 {
    page.rsplit(':').next().unwrap().parse().expect("a port")
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited five seconds for {what}");
}

/// The page's own HTTP, done by hand so this test measures the server
/// rather than a client library.
fn get(page: &str, path: &str) -> (u16, String) {
    let address = page.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("the page is listening");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("the request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let status: u16 = answer
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    let body = answer.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

/// What an app's resources are called on this machine's node, with the
/// machine's own name — which the node service puts first (N-28) — taken
/// back off, so a test reads the app's words.
fn labels(app: &Arc<App>) -> Vec<String> {
    let machine = format!("{} · ", app.machine_label());
    app.node()
        .receiver_states()
        .into_iter()
        .map(|state| {
            state
                .label
                .strip_prefix(&machine)
                .map(str::to_string)
                .unwrap_or(state.label)
        })
        .collect()
}

/// What a controller calls an app's `label` on this machine.
fn named(app: &Arc<App>, label: &str) -> String {
    format!("{} · {label}", app.machine_label())
}

fn id_of(app: &Arc<App>, label: &str) -> Option<String> {
    let body = app.node().read("/x-nmos/node/v1.3/receivers").body;
    serde_json::from_str::<Value>(&body)
        .ok()?
        .as_array()?
        .iter()
        .find(|receiver| receiver["label"] == named(app, label))
        .and_then(|receiver| receiver["id"].as_str().map(str::to_string))
}

/// N-03's first acceptance line, through the real host: an application
/// registers a receiver, and this machine's node advertises it — the only
/// receiver there, since Bench declares none of its own (V-06).
#[test]
fn an_app_registers_with_the_node_bench_is_hosting() {
    let (app, page, dir) = bench("registers");
    assert_eq!(
        labels(&app),
        Vec::<String>::new(),
        "Bench declares no receivers"
    );

    let client = Client::attach("lunalux-obs", "1", port_of(&page));
    client.register_receiver("3f2a", "Camera 4", "An OBS source on this machine", None);

    until("the source to reach the node", || {
        labels(&app).contains(&"Camera 4".to_string())
    });
    assert_eq!(labels(&app), ["Camera 4"]);
    // N-28: a controller reads it with the machine first.
    assert_eq!(
        app.node().receiver_states()[0].label,
        format!("{} · Camera 4", app.machine_label())
    );

    // …and is visible to a controller as one of this machine's receivers,
    // which is the whole point: Bench's own Connections panel reads its own
    // node over IS-04 exactly as a controller elsewhere does.
    assert!(id_of(&app, "Camera 4").is_some());

    drop(client);
    until("the resource to leave when the app quits", || {
        !labels(&app).contains(&"Camera 4".to_string())
    });
    std::fs::remove_dir_all(dir).ok();
}

/// TR-08 / ADR 0035 decision 4, through the real host: every receiver an
/// app registers — an OBS source here, but the wiring is Bench's, not the
/// app's, so a tile or a Viewer window gets the same answer — advertises
/// this machine's own cap, computed from its configured interface's link
/// MTU, without the app saying anything about it beside `media_types`.
#[test]
fn a_registered_receiver_advertises_this_machines_max_udp_cap() {
    let loopback = lunalux_net::list_interfaces()
        .expect("this host has interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface");
    assert!(
        loopback
            .mtu
            .is_some_and(|mtu| mtu >= lunalux_net::JUMBO_MTU),
        "the loopback interface is jumbo-capable on both platforms this project targets"
    );

    let dir = scratch("max-udp-cap");
    let mut config = Config::default();
    config.bench.results = dir.join("results");
    config.network.interface = Some(loopback.name.clone());
    let app = App::new(config, dir.join("config.toml"));
    let page = serve_for_test(&app);

    let client = Client::attach("lunalux-obs", "1", port_of(&page));
    client.register_receiver("3f2a", "Camera 4", "An OBS source on this machine", None);
    until("the source to reach the node", || {
        labels(&app).contains(&"Camera 4".to_string())
    });

    let body = app.node().read("/x-nmos/node/v1.3/receivers").body;
    let receivers: Value = serde_json::from_str(&body).unwrap();
    let camera = receivers
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["label"] == named(&app, "Camera 4"))
        .expect("registered");
    assert_eq!(
        camera["caps"]["constraint_sets"],
        json!([{ "urn:x-lunalux:cap:transport:max_udp": { "maximum": 8960 } }]),
        "{camera}"
    );

    drop(client);
    std::fs::remove_dir_all(dir).ok();
}

/// N-18: the engine document says which build each attached app is — its
/// own and the library it linked — and `null` for an app that did not say,
/// which Machines reads as "unknown".
#[test]
fn the_engine_says_which_build_each_attached_app_is() {
    let (_app, page, dir) = bench("attached-build");
    let plugin = Client::attach_as(
        "lunalux-obs",
        "1",
        Build {
            version: Some("v0.3.1-12-gabc1234".into()),
            library: Some("v0.3.1-40-gdef5678".into()),
        },
        port_of(&page),
    );
    let old = Client::attach("lunalux-obs", "2", port_of(&page));
    until("both to attach", || {
        plugin.presence().attached && old.presence().attached
    });

    let (status, body) = get(&page, "/api/v1/engine");
    assert_eq!(status, 200, "{body}");
    let engine: Value = serde_json::from_str(&body).expect("JSON");
    let attached = engine["attached"].as_array().expect("attached[]");
    let by = |instance: &str| {
        attached
            .iter()
            .find(|a| a["instance"] == instance)
            .unwrap_or_else(|| panic!("instance {instance} in {attached:?}"))
            .clone()
    };
    assert_eq!(by("1")["version"], "v0.3.1-12-gabc1234");
    assert_eq!(by("1")["library"], "v0.3.1-40-gdef5678");
    assert_eq!(by("2")["version"], Value::Null);
    assert_eq!(by("2")["library"], Value::Null);

    drop(plugin);
    drop(old);
    std::fs::remove_dir_all(dir).ok();
}

/// V-06's contract with LunaLux Viewer: a window registers as
/// `window/<id>` from the app `lunalux-viewer`, and the node files it under
/// `lunalux-viewer:window/<id>` — the key Bench's one-time slot move
/// re-keys old slot identities to, so the two must agree.
#[test]
fn a_viewer_window_is_filed_under_the_key_the_slot_move_writes() {
    let (app, page, dir) = bench("viewer-window");
    let client = Client::attach("lunalux-viewer", "1", port_of(&page));
    client.register_receiver("window/1", "viewer.Pikachu", "", None);
    until("the window to reach the node", || {
        app.node()
            .receiver_states()
            .iter()
            .any(|state| state.key == lunalux_bench::viewer_app::window_key("1"))
    });
    drop(client);
    std::fs::remove_dir_all(dir).ok();
}

/// The routing split (ADR 0022): an activation for an application's
/// resource goes to that application.
#[test]
fn an_activation_for_an_apps_receiver_goes_to_the_app_not_to_bench() {
    let (app, page, dir) = bench("routing");
    let client = Client::attach("lunalux-obs", "1", port_of(&page));
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        id_of(&app, "Camera 4").is_some()
    });
    let id = id_of(&app, "Camera 4").expect("registered");

    // A controller routes a stream to it, through the node's own API — the
    // same call `crate::node::answer` makes for a real request.
    let answer = app.node().respond(
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
        Some(
            &json!({
                "sender_id": Value::Null,
                "master_enable": true,
                "transport_file": { "type": "application/sdp", "data": SDP },
                "activation": { "mode": "activate_immediate" },
            })
            .to_string(),
        ),
    );
    assert_eq!(answer.response.status, 200, "{}", answer.response.body);
    assert_eq!(answer.changes.len(), 1);
    for change in &answer.changes {
        app.apply_receiver_change(change);
    }

    let mut arrived = None;
    until("the activation to reach the app", || {
        if let Some(change) = client.take_change("3f2a") {
            let on = change.receiving;
            arrived = Some(change);
            return on;
        }
        false
    });
    let change = arrived.expect("an activation");
    assert_eq!(change.sdp.as_deref(), Some(SDP));
    std::fs::remove_dir_all(dir).ok();
}

/// MV-18, through the real host: a controller patches a sender into an
/// app's receiver, naming it by IS-04 id as IS-05 does, and the app is told
/// what the engine's routing view calls that sender — the words its tile
/// will say. The view is stood in for by the lookup `App::spawn_discovery`
/// hands the service (discovery needs a network this test does not have);
/// the view's own naming is `connections::sender_name`'s test.
#[test]
fn an_activation_tells_the_app_what_the_network_calls_its_sender() {
    let (app, page, dir) = bench("sender-name");
    const SENDER: &str = "0f7c3e1a-5b2d-4c8e-9a1f-2d3c4b5a6e7f";
    app.node_service()
        .name_senders(|id| (id == SENDER).then(|| "BMD Unit A · SDI 1".to_string()));
    let client = Client::attach("lunalux-multiview", "1", port_of(&page));
    client.register_receiver("tile-1", "multiview.Tile 1", "", None);
    until("the tile to reach the node", || {
        id_of(&app, "multiview.Tile 1").is_some()
    });
    let id = id_of(&app, "multiview.Tile 1").expect("registered");

    let answer = app.node().respond(
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
        Some(
            &json!({
                "sender_id": SENDER,
                "master_enable": true,
                "transport_file": { "type": "application/sdp", "data": SDP },
                "activation": { "mode": "activate_immediate" },
            })
            .to_string(),
        ),
    );
    assert_eq!(answer.response.status, 200, "{}", answer.response.body);
    for change in &answer.changes {
        app.apply_receiver_change(change);
    }

    let mut arrived = None;
    until("the activation to reach the app", || {
        arrived = client.take_change("tile-1");
        arrived.as_ref().is_some_and(|change| change.receiving)
    });
    let change = arrived.expect("an activation");
    assert_eq!(change.sender_id.as_deref(), Some(SENDER));
    assert_eq!(change.sender_name.as_deref(), Some("BMD Unit A · SDI 1"));
    std::fs::remove_dir_all(dir).ok();
}

/// The worry a long poll always raises, answered: while an application is
/// parked on the changes route, the page this server exists for is still
/// answering, promptly.
#[test]
fn a_parked_long_poll_does_not_stall_the_page() {
    let (app, page, dir) = bench("parked");
    let client = Client::attach("lunalux-obs", "1", port_of(&page));
    client.register_receiver("3f2a", "Camera 4", "", None);
    until("the source to reach the node", || {
        labels(&app).contains(&"Camera 4".to_string())
    });

    // The client's poller is now parked on the service's changes route for
    // fifteen seconds. Ask the page for something in the meantime.
    let started = Instant::now();
    let (status, body) = get(&page, "/api/v1/status");
    let spent = started.elapsed();
    assert_eq!(status, 200);
    assert!(body.contains("headline"), "{body}");
    assert!(
        spent < Duration::from_secs(2),
        "the page waited {spent:?} behind a parked long poll"
    );
    std::fs::remove_dir_all(dir).ok();
}

/// The prefix is the contract (ADR 0022): a future daemon serves these
/// paths unchanged, so they are checked here rather than assumed.
#[test]
fn the_service_answers_under_its_versioned_prefix_and_nowhere_else() {
    let (_app, page, dir) = bench("prefix");

    let (status, body) = get(&page, &wire::url(wire::CHANGES, "token=nobody"));
    assert_eq!(status, 401, "{body}");
    let body: Value = serde_json::from_str(&body).expect("JSON");
    assert!(wire::says_attach_again(&body), "{body}");

    // A route that does not exist under the prefix is the service's 404,
    // not the page's.
    let (status, _) = get(&page, "/node-service/v1/nonesuch");
    assert_eq!(status, 404);

    // And the page's own routes are untouched by any of it.
    let (status, _) = get(&page, "/api/v1/catalog");
    assert_eq!(status, 200);
    std::fs::remove_dir_all(dir).ok();
}

/// The sweep rides the timer Bench already had, so a crashed application's
/// resources come off the node with nobody having asked.
///
/// Two halves, because the interesting one cannot be hurried here: *what*
/// expiry does is `lunalux-node-service`'s own tests, which run it with a
/// lease of zero; that Bench *calls* it, on the loop that already notices
/// scheduled activations and closed windows, is this. The real thirty
/// seconds are waited out once, against a real `kill -9`, in
/// `lunalux-obs/scripts/nmos-acceptance.sh`.
#[test]
fn the_timer_bench_already_had_sweeps_the_service() {
    let (app, page, dir) = bench("sweep");
    let port = port_of(&page);

    // An application that attaches, registers, and then stops speaking —
    // which is what a `kill -9` looks like from here. Driven by hand rather
    // than with `Client`, because a live client renews its lease for ever,
    // which is exactly what a lease is for.
    let attach = post(
        port,
        wire::ATTACH,
        json!({ "app": "gone-app", "instance": "1" }),
    );
    let token = attach["token"].as_str().expect("a token").to_string();
    post(
        port,
        wire::RECEIVER,
        json!({ "token": token, "key": "3f2a", "label": "A source that crashed" }),
    );
    until("the resource to reach the node", || {
        labels(&app).contains(&"A source that crashed".to_string())
    });

    // The poller's own call, made here rather than waited for. A lease that
    // has not run out survives it, which is the half of the behaviour that
    // would otherwise only be noticed by an OBS source vanishing mid-show.
    app.node_service().sweep();
    assert!(
        labels(&app).contains(&"A source that crashed".to_string()),
        "a lease with time left on it was swept"
    );
    assert_eq!(app.node_service().attachments().len(), 1);

    // …and that the loop really makes that call. The same guard
    // `startup.rs` puts on both entry points bringing NMOS up, for the same
    // reason: this one is a convention until something checks it, and the
    // cost of it silently not happening is a ghost resource on the node
    // that no controller can explain.
    let app_source = include_str!("../src/app.rs");
    let reconcile = app_source
        .split("pub fn reconcile_receivers")
        .nth(1)
        .expect("the poller's reconcile step");
    assert!(
        reconcile
            .split("\n    pub fn ")
            .next()
            .unwrap_or_default()
            .contains("node_service.sweep()"),
        "nothing expires a lease: an application that crashed would stay on this machine's node"
    );

    std::fs::remove_dir_all(dir).ok();
}

fn post(port: u16, route: &str, body: Value) -> Value {
    let address = format!("127.0.0.1:{port}");
    let mut stream = TcpStream::connect(&address).expect("the page is listening");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let payload = body.to_string();
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: \
         application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        wire::url(route, ""),
        payload.len()
    );
    stream.write_all(request.as_bytes()).expect("the request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let body = answer.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    serde_json::from_str(body).unwrap_or(Value::Null)
}
