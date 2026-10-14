//! N-12, end to end on loopback: the door lets in exactly the site token,
//! and one engine's page drives another engine — and that engine's wall —
//! through itself.
//!
//! The door normally listens on the NMOS link's address; here it listens
//! on `127.0.0.1` on a port of its own, which exercises the same listener
//! and the same checks. Nothing is discovered: each engine's list of the
//! others is set by hand (`Machines::fixed`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use lunalux_bench::app::App;
use lunalux_bench::network::{LocalApp, Machine, Machines};
use lunalux_config::Config;

mod support;
use support::{free_port, serve_for_test};

const TOKEN: &str = "studio-b-7f3a";

struct Answer {
    status: u16,
    headers: String,
    body: Value,
}

fn call(base: &str, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> Answer {
    let (status, headers, body) = call_text(base, method, path, token, body);
    Answer {
        status,
        headers,
        body: serde_json::from_str(&body).unwrap_or(Value::Null),
    }
}

/// [`call`], with the answer's body as it came: a page rather than JSON.
fn call_text(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String, String) {
    let address = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("it is listening");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    let body = body.unwrap_or("");
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("X-LunaLux-Token: {token}\r\n"));
    }
    if !body.is_empty() {
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).expect("the request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    (status, head.to_string(), body.to_string())
}

fn engine(name: &str, token: &str) -> Arc<App> {
    let dir =
        std::env::temp_dir().join(format!("lunalux-bench-door-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let mut config = Config::default();
    config.bench.results = dir.join("results");
    config.bench.site_token = token.to_string();
    App::new(config, dir.join("config.toml"))
}

/// Opens `app`'s door on a loopback port of its own.
fn open_door(app: &Arc<App>) -> String {
    for _ in 0..5 {
        let port = free_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        if lunalux_bench::server::open_network_door(Arc::clone(app), addr).is_ok() {
            return format!("http://127.0.0.1:{port}");
        }
    }
    panic!("the door could not bind");
}

#[test]
fn the_door_lets_in_the_site_token_and_nothing_else() {
    let app = engine("token", TOKEN);
    let door = open_door(&app);

    let none = call(&door, "GET", "/api/v1/engine", None, None);
    assert_eq!(none.status, 401, "{}", none.body);
    let wrong = call(&door, "GET", "/api/v1/engine", Some("studio-b-0000"), None);
    assert_eq!(wrong.status, 401);
    assert!(
        wrong.body["error"]
            .as_str()
            .unwrap()
            .contains("different site token"),
        "{}",
        wrong.body
    );

    let right = call(&door, "GET", "/api/v1/engine", Some(TOKEN), None);
    assert_eq!(right.status, 200, "{}", right.body);
    assert_eq!(right.body["version"], lunalux_bench::VERSION);
    assert!(right.body["node_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert!(right.body["senders"].is_array());
    // TR-08: read fresh, not assumed — a machine with no interface
    // configured (as this test's bare `Config::default()` is) says so
    // rather than guessing an MTU.
    assert!(
        right.body["media_interface_mtu"].is_null(),
        "{}",
        right.body
    );

    // The node service stays this machine's own, and an engine is never a
    // hop to a third.
    let service = call(&door, "GET", "/node-service/v1/ptp", Some(TOKEN), None);
    assert_eq!(service.status, 403);
    let hop = call(&door, "GET", "/machines/anything/", Some(TOKEN), None);
    assert_eq!(hop.status, 403);
    // …but its PTP document is readable through the automation API.
    let ptp = call(&door, "GET", "/api/v1/ptp", Some(TOKEN), None);
    assert_eq!(ptp.status, 200, "{}", ptp.body);
    assert!(ptp.body.get("enabled").is_some(), "{}", ptp.body);
}

/// TR-08: the loopback interface's own link MTU is large on both
/// platforms this project targets (16384 on macOS, 65536 on Linux), so
/// pointing the configured interface at it is a real, hardware-free way
/// to prove `/api/v1/engine` reads an actual MTU rather than a constant.
#[test]
fn engine_json_reports_the_configured_interfaces_own_mtu() {
    let loopback = lunalux_net::list_interfaces()
        .expect("this host has interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface");
    let mtu = loopback.mtu.expect("the loopback interface's MTU reads");

    let dir = std::env::temp_dir().join(format!("lunalux-bench-door-mtu-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let mut config = Config::default();
    config.bench.results = dir.join("results");
    config.bench.site_token = TOKEN.to_string();
    config.network.interface = Some(loopback.name.clone());
    let app = App::new(config, dir.join("config.toml"));

    let door = open_door(&app);
    let answer = call(&door, "GET", "/api/v1/engine", Some(TOKEN), None);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(
        answer.body["media_interface_mtu"],
        json!(mtu),
        "{}",
        answer.body
    );
}

#[test]
fn a_machine_with_no_site_token_says_so_through_its_door() {
    let app = engine("none", "");
    let door = open_door(&app);
    let answer = call(&door, "GET", "/api/v1/engine", Some(TOKEN), None);
    assert_eq!(answer.status, 403);
    assert!(
        answer.body["error"]
            .as_str()
            .unwrap()
            .contains("no site token set"),
        "{}",
        answer.body
    );
    // Loopback needs none.
    let page = serve_for_test(&app);
    assert_eq!(call(&page, "GET", "/api/v1/engine", None, None).status, 200);
}

/// R-46 and N-12 together: the capture setup raises macOS's password
/// dialog on the machine that runs it, so another machine may not ask for
/// it, even with the site token. Nothing is run and no dialog is raised.
#[test]
fn the_door_refuses_a_capture_setup_asked_for_from_another_machine() {
    let app = engine("capture", TOKEN);
    let door = open_door(&app);
    // R-41: and by its 0.3 name, which must not be a way round the door.
    for path in ["/api/v1/capture/setup", "/api/capture/setup"] {
        let answer = call(&door, "POST", path, Some(TOKEN), None);
        assert_eq!(answer.status, 403, "{path}: {}", answer.body);
        assert!(
            answer.body["error"]
                .as_str()
                .unwrap()
                .contains("that machine's own screen"),
            "{path}: {}",
            answer.body
        );
    }
}

/// R-41 (ADR 0033 §4): every page route is under `/api/v1/`. The 0.3 path
/// answers the same for one release, on loopback and through the door,
/// and says in its headers that it is deprecated and where the route went.
#[test]
fn an_old_api_path_answers_for_one_release_and_says_where_it_went() {
    let app = engine("aliases", TOKEN);
    let page = serve_for_test(&app);
    let current = call(&page, "GET", "/api/v1/settings", None, None);
    assert_eq!(current.status, 200, "{}", current.body);
    assert!(
        !current.headers.to_ascii_lowercase().contains("deprecation"),
        "{}",
        current.headers
    );
    let old = call(&page, "GET", "/api/settings", None, None);
    assert_eq!(old.status, 200, "{}", old.body);
    assert_eq!(old.body, current.body);
    let headers = old.headers.to_ascii_lowercase();
    assert!(headers.contains("deprecation: true"), "{}", old.headers);
    assert!(
        headers.contains("link: </api/v1/settings>; rel=\"successor-version\""),
        "{}",
        old.headers
    );
    // The next request on the same worker is not marked by the last one.
    let after = call(&page, "GET", "/api/v1/settings", None, None);
    assert!(!after.headers.to_ascii_lowercase().contains("deprecation"));
    // Through the door too, with the token, like every route there.
    let door = open_door(&app);
    let through = call(&door, "GET", "/api/engine", Some(TOKEN), None);
    assert_eq!(through.status, 200, "{}", through.body);
    assert!(through
        .headers
        .to_ascii_lowercase()
        .contains("deprecation: true"));
    // Something that was never a route is still not one.
    assert_eq!(
        call(&page, "GET", "/api/no-such-thing", None, None).status,
        404
    );
}

/// N-21: an automation system turns a sender on through the door, with
/// the site token like everything else there. This engine is not looking
/// for devices, so the switch is answered with that sentence — which
/// shows the route is reached, and refused only for its own reason.
#[test]
fn the_sender_switch_is_an_api_route_behind_the_site_token() {
    let app = engine("switch", TOKEN);
    let door = open_door(&app);
    let body = r#"{"node":"bmd-unit-a","sender":"s1","on":true}"#;

    let none = call(
        &door,
        "POST",
        "/api/v1/connections/switch",
        None,
        Some(body),
    );
    assert_eq!(none.status, 401, "{}", none.body);

    for path in [
        "/api/v1/connections/switch",
        "/api/v1/connections/switch-all",
    ] {
        let body = if path.ends_with("-all") {
            r#"{"node":"bmd-unit-a","device":"d1"}"#
        } else {
            body
        };
        let answer = call(&door, "POST", path, Some(TOKEN), Some(body));
        assert_eq!(answer.status, 400, "{path}: {}", answer.body);
        assert!(
            answer.body["error"]
                .as_str()
                .unwrap()
                .contains("not looking for devices"),
            "{path}: {}",
            answer.body
        );
        // A change is a POST: a link or a prefetch never switches a sender.
        let get = call(&door, "GET", path, Some(TOKEN), None);
        assert_eq!(get.status, 400);
        assert_eq!(get.body["error"], "Turn a sender on or off with a POST.");
    }

    let unsaid = call(
        &door,
        "POST",
        "/api/v1/connections/switch",
        Some(TOKEN),
        Some(r#"{"node":"bmd-unit-a","sender":"s1"}"#),
    );
    assert_eq!(unsaid.status, 400);
    assert_eq!(unsaid.body["error"], "Say \"on\": true or false.");
}

/// Every request a fake wall was sent: `"<METHOD> <url>"` and its body.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A fake wall: `GET /api/v1/wall` says its name, a `PATCH` is recorded
/// and answered with what the wall now is — MV-10's shape.
fn fake_wall() -> (u16, Seen) {
    let port = free_port();
    let server = tiny_http::Server::http(("127.0.0.1", port)).expect("the fake wall binds");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            record.lock().unwrap().push((
                format!("{} {}", request.method(), request.url()),
                body.clone(),
            ));
            let layout = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|b| b["layout"].as_str().map(str::to_string))
                .unwrap_or_else(|| "2x2".into());
            let reply = json!({ "wall": { "name": "Studio wall", "layout": layout } });
            let _ = request.respond(tiny_http::Response::from_string(reply.to_string()));
        }
    });
    (port, seen)
}

/// The acceptance line, on loopback: from one engine's page, read another
/// engine and change its wall's layout. The browser talks only to its own
/// engine; that engine forwards with the site token; the far engine
/// forwards to its wall on loopback.
#[test]
fn one_engines_page_drives_another_engine_and_its_wall_through_itself() {
    let (wall_port, seen) = fake_wall();
    let far = engine("far", TOKEN);
    far.set_machines(Machines::fixed(
        Vec::new(),
        vec![LocalApp {
            kind: "wall",
            name: "Studio wall".into(),
            port: wall_port,
        }],
    ));
    let far_door = open_door(&far);

    let near = engine("near", TOKEN);
    near.set_machines(Machines::fixed(
        vec![Machine {
            key: "node-far".into(),
            label: "lab-brat".into(),
            href: format!("{far_door}/"),
            nmos_name: Some("lab-brat".into()),
            found_by: vec!["dns-sd"],
            is_self: false,
            engine: None,
            problem: None,
            checked_at_unix_ms: 0,
        }],
        Vec::new(),
    ));
    let page = serve_for_test(&near);

    // Its page is served under a trailing slash, so its relative URLs land
    // under it too.
    let bare = call(&page, "GET", "/machines/node-far", None, None);
    assert_eq!(bare.status, 301);
    assert!(
        bare.headers.contains("Location: node-far/"),
        "{}",
        bare.headers
    );

    let engine = call(&page, "GET", "/machines/node-far/api/v1/engine", None, None);
    assert_eq!(engine.status, 200, "{}", engine.body);
    assert_eq!(engine.body["apps"][0]["kind"], "wall");
    assert_eq!(engine.body["apps"][0]["page"], format!("apps/{wall_port}/"));

    let changed = call(
        &page,
        "PATCH",
        &format!("/machines/node-far/apps/{wall_port}/api/v1/wall"),
        None,
        Some(r#"{"layout":"3x3"}"#),
    );
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert_eq!(changed.body["wall"]["layout"], "3x3");
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(line, body)| line == "PATCH /api/v1/wall" && body == r#"{"layout":"3x3"}"#),
        "{seen:?}"
    );

    // A machine not on the list, and a port no wall is on, are refused.
    assert_eq!(
        call(&page, "GET", "/machines/nobody/api/v1/engine", None, None).status,
        404
    );
    assert_eq!(
        call(&page, "GET", "/machines/node-far/apps/9/", None, None).status,
        404
    );
    // A far engine whose token differs refuses the near one's.
    far.set_site_token("studio-b-0000").expect("a new token");
    let refused = call(&page, "GET", "/machines/node-far/api/v1/engine", None, None);
    assert_eq!(refused.status, 401, "{}", refused.body);
}

/// A fake wall that serves a page as well as its API: `GET /` is HTML,
/// everything else the wall's JSON.
fn fake_wall_page() -> u16 {
    let port = free_port();
    let server = tiny_http::Server::http(("127.0.0.1", port)).expect("the fake wall binds");
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (body, kind) = if request.url() == "/" {
                (
                    "<!doctype html><title>Multiview 1 — LunaLux Multiview</title><p>the wall</p>",
                    "text/html; charset=utf-8",
                )
            } else {
                (r#"{"wall":{"name":"Multiview 1"}}"#, "application/json")
            };
            let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], kind.as_bytes())
                .expect("a valid header");
            let _ = request.respond(tiny_http::Response::from_string(body).with_header(header));
        }
    });
    port
}

/// R-51, bench day 3.5: a wall's page opened from Machines "has no back
/// button so I cannot escape back to lunalux settings; im stuck in the
/// multiviewer." Through the engine, the page carries Settings' bar —
/// whose it is, fixed at the top, Back to the Machines list, and the
/// window's title — yellow when it is another machine's. Its API answers
/// are untouched.
#[test]
fn a_walls_page_through_the_engine_carries_settings_bar_and_its_api_does_not() {
    let wall_port = fake_wall_page();
    let far = engine("bar-far", TOKEN);
    far.set_machines(Machines::fixed(
        Vec::new(),
        vec![LocalApp {
            kind: "wall",
            name: "Multiview 1".into(),
            port: wall_port,
        }],
    ));
    let far_door = open_door(&far);
    let near = engine("bar-near", TOKEN);
    near.set_machines(Machines::fixed(
        vec![Machine {
            key: "node-far".into(),
            label: "the-brain".into(),
            href: format!("{far_door}/"),
            nmos_name: Some("the-brain".into()),
            found_by: vec!["dns-sd"],
            is_self: false,
            engine: None,
            problem: None,
            checked_at_unix_ms: 0,
        }],
        Vec::new(),
    ));

    // The machine's own wall, from its own Settings.
    let own_page = serve_for_test(&far);
    let (status, _, own) = call_text(&own_page, "GET", &format!("/apps/{wall_port}/"), None, None);
    assert_eq!(status, 200, "{own}");
    assert!(
        own.starts_with("<!doctype html><title>Multiview 1"),
        "{own}"
    );
    assert!(own.contains("id=\"lunalux-settings-bar\""), "{own}");
    assert!(own.contains(">Back</button>"), "{own}");
    assert!(own.contains("location.href='/#machines'"), "{own}");
    assert!(own.contains("position:fixed;top:0"), "{own}");
    assert!(own.contains("· Multiview 1</span>"), "{own}");
    assert!(own.contains("var want=\"LunaLux Settings — "), "{own}");
    assert!(
        !own.contains("#fbbf24"),
        "this machine's wall is not yellow: {own}"
    );

    // Another machine's wall, through this engine and that one.
    let page = serve_for_test(&near);
    let (status, _, far_wall) = call_text(
        &page,
        "GET",
        &format!("/machines/node-far/apps/{wall_port}/"),
        None,
        None,
    );
    assert_eq!(status, 200, "{far_wall}");
    assert!(
        far_wall.contains("id=\"lunalux-settings-bar\""),
        "{far_wall}"
    );
    assert!(
        far_wall.contains("#fbbf24"),
        "another machine's wall is yellow: {far_wall}"
    );
    assert_eq!(
        far_wall.matches("lunalux-settings-bar\"").count(),
        1,
        "one bar"
    );

    // The wall's API is the wall's own answer, byte for byte.
    let (status, _, api) = call_text(
        &page,
        "GET",
        &format!("/machines/node-far/apps/{wall_port}/api/v1/wall"),
        None,
        None,
    );
    assert_eq!(status, 200, "{api}");
    assert_eq!(api, r#"{"wall":{"name":"Multiview 1"}}"#);
}
