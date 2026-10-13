//! N-22: a stopped pattern row stays stopped — with the real engine
//! binary and a real signal, the way the-brain was restarted.
//!
//! the-brain, 2026-09-29: both rows stopped from Settings, the engine
//! restarted with `systemctl --user restart` (SIGTERM, R-43's clean quit),
//! and eight seconds later both 1080p60 rows were sending again with
//! nothing in `pattern-rows.started.json` to say why. A controller had
//! started them once (a patch from Connections enables the sender over
//! IS-05), and the node kept that start through the operator's Stop.
//!
//! So this does what the operator and the controller did: the page starts
//! row 1 (a small raster, on the loopback interface), a controller enables
//! it over IS-05, the page stops it, SIGTERM, start again, wait 15 s. The
//! row is idle, the file is `{}`, and nothing in the second run's log says
//! a row started.

#![cfg(unix)]

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::{free_port, wait_until};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-n22-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One HTTP/1.1 request on loopback, answered as (status, body).
fn http(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

fn json_of(port: u16, path: &str) -> Value {
    serde_json::from_str(&http(port, "GET", path, None).1).unwrap_or(Value::Null)
}

struct Engine {
    child: Child,
    port: u16,
}

fn launch(settings: &Path) -> Engine {
    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_lunalux-bench"))
        .arg("--config")
        .arg(settings)
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let up = wait_until(Duration::from_secs(20), || {
        TcpStream::connect(("127.0.0.1", port)).ok()
    });
    assert!(up.is_some(), "the engine never served its page");
    Engine { child, port }
}

/// SIGTERM, as `systemctl stop` sends it, and everything the engine said.
fn quit(mut engine: Engine) -> String {
    // SAFETY: a signal to the child this test started.
    unsafe { libc::kill(engine.child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if engine.child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() > deadline {
            let _ = engine.child.kill();
            panic!("the engine did not quit on SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut said = String::new();
    engine
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    said
}

/// Row 1's sender id on the node, found by its label as a controller does.
fn row_one(node_port: u16) -> String {
    let senders = wait_until(Duration::from_secs(10), || {
        let list = json_of(node_port, "/x-nmos/node/v1.3/senders");
        list.as_array().filter(|l| !l.is_empty()).cloned()
    })
    .expect("the node lists its pattern rows");
    senders
        .iter()
        .find(|s| {
            s["label"]
                .as_str()
                .is_some_and(|l| l.ends_with(" · Pattern 1"))
        })
        .and_then(|s| s["id"].as_str())
        .expect("Pattern 1 is a sender")
        .to_string()
}

#[test]
fn a_row_a_controller_started_and_the_operator_stopped_stays_stopped_across_sigterm() {
    let directory = temp_dir("stays-stopped");
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    // Off the network, as `quit.rs`'s engine is: a node on loopback is not
    // advertised, and its registry is a port nothing answers on.
    config.network.interface = lunalux_net::list_interfaces()
        .unwrap()
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .map(|i| i.name);
    config.registry.address = Some("127.0.0.1".into());
    config.registry.port = free_port();
    let node_port = free_port();
    config.node.port = node_port;
    let settings = directory.join("config.toml");
    std::fs::write(&settings, config.to_toml()).unwrap();
    let started_file = directory.join("pattern-rows.started.json");

    // The first run: the page starts row 1, a controller enables it, the
    // page stops it.
    let engine = launch(&settings);
    let sink = free_port();
    let (status, body) = http(
        engine.port,
        "POST",
        "/api/v1/demo/start",
        Some(
            &json!({ "sender": 0, "pattern": "bars", "width": 320, "height": 180,
                      "rate": 30, "destination": format!("239.44.22.1:{sink}") }),
        ),
    );
    assert_eq!(status, 200, "{body}");
    let id = row_one(node_port);
    let (status, body) = http(
        node_port,
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
        Some(&json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } })),
    );
    assert_eq!(status, 200, "a controller's enable: {body}");
    // The node remembers the controller's start (N-07) — the memory the-brain
    // replayed on every restart.
    let memory = directory.join("nmos-node-state.active.json");
    let remembered = || {
        std::fs::read_to_string(&memory)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|doc| doc["senders"].get("pattern:Pattern 1").is_some())
    };
    assert!(
        remembered(),
        "the controller's start is not in the node's memory"
    );
    let (status, body) = http(
        engine.port,
        "POST",
        "/api/v1/demo/stop",
        Some(&json!({ "sender": 0 })),
    );
    assert_eq!(status, 200, "{body}");
    assert!(
        !remembered(),
        "the operator's Stop left the controller's start remembered"
    );
    let first = quit(engine);
    assert!(
        first.contains(
            "Pattern 1 is starting, asked for by the Settings page or the API, from 127.0.0.1"
        ),
        "a start from the page is logged with who asked: {first}"
    );
    assert!(
        first.contains("Pattern 1 stopped by the operator"),
        "{first}"
    );

    // The second run: nothing starts.
    let engine = launch(&settings);
    std::thread::sleep(Duration::from_secs(15));
    let demo = json_of(engine.port, "/api/v1/demo");
    let state = &demo["senders"][0]["state"];
    let live = state.is_object() && state["finished"] != Value::Bool(true);
    let file = std::fs::read_to_string(&started_file).unwrap_or_default();
    let second = quit(engine);
    assert!(
        !live,
        "a row the operator stopped is live after a restart: {state}\n{second}"
    );
    assert_eq!(
        file.trim(),
        "{}",
        "the row is remembered as started: {second}"
    );
    assert!(
        !second.contains("is starting, asked for by"),
        "something started a row after the restart: {second}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
