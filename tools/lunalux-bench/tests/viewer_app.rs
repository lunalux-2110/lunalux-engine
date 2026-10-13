//! V-06: LunaLux Viewer is an application, and the engine stops owning
//! viewer slots.
//!
//! The owner, bench day 2026-09-27: a controller showed three patchable
//! viewer windows when only one had been opened. So:
//!
//! - the engine advertises **no** viewer receivers of its own, whatever
//!   `[viewer] slots` says — Viewer's windows register their own through
//!   the node service, and only once they exist;
//! - a machine upgrading keeps its slots, once, as Viewer's windows —
//!   names, UUIDs and routes (`lunalux_bench::viewer_app`);
//! - this page opens Viewer and links to its page, and nothing more.
//!
//! Loopback, a fake launcher, no window.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};
use lunalux_nmos_node::{Identity, STATE_FILE_NAME};

mod support;
use support::serve_for_test;

/// Records what was launched, and opens nothing.
#[derive(Default)]
struct FakeLauncher {
    launched: Mutex<Vec<(Binary, Vec<String>)>>,
}

struct FakeProcess;

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        ProcessState::Running
    }
    fn kill(&mut self) {}
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        self.launched.lock().unwrap().push((binary, args.to_vec()));
        Ok(Box::new(FakeProcess))
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-viewer-app-it-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(directory: &Path, slots: &[&str]) -> lunalux_config::Config {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    config.viewer.slots = slots.iter().map(|s| s.to_string()).collect();
    config
}

fn start(directory: &Path, slots: &[&str]) -> (Arc<App>, Arc<FakeLauncher>) {
    let launcher = Arc::new(FakeLauncher::default());
    let app = App::new_with_launcher(
        config(directory, slots),
        directory.join("config.toml"),
        Arc::clone(&launcher) as Arc<dyn ProcessLauncher>,
    );
    (app, launcher)
}

fn receiver_keys(app: &App) -> Vec<String> {
    app.node()
        .receiver_states()
        .into_iter()
        .map(|state| state.key)
        .collect()
}

#[test]
fn a_fresh_engine_advertises_no_viewer_receivers() {
    for (name, slots) in [
        ("fresh-default", &["Viewer 1", "Viewer 2"][..]),
        ("fresh-named", &["Program", "Preview", "Confidence"][..]),
    ] {
        let directory = temp_dir(name);
        let (app, _) = start(&directory, slots);
        assert_eq!(receiver_keys(&app), Vec::<String>::new(), "{slots:?}");
        let listed = app.node().read("/x-nmos/node/v1.3/receivers").body;
        assert_eq!(listed.trim(), "[]", "{slots:?}");
        drop(app);
        std::fs::remove_dir_all(&directory).ok();
    }
}

/// An upgrading machine: its slots were advertised before, so its identity
/// file has them. The first start writes Viewer's file, moves the ids, and
/// still advertises nothing itself.
#[test]
fn slots_from_before_become_viewer_windows_at_the_first_start() {
    let directory = temp_dir("upgrade");
    let program = Identity::open(directory.join(STATE_FILE_NAME)).id_for("receiver:viewer:Program");

    let (app, _) = start(&directory, &["Program", "Preview"]);
    assert_eq!(receiver_keys(&app), Vec::<String>::new());

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(directory.join("viewer.json")).unwrap())
            .unwrap();
    assert_eq!(state["next_id"], 3);
    assert_eq!(state["windows"][0]["name"], "Program");
    assert_eq!(state["windows"][0]["open"], true);
    assert_eq!(state["windows"][1]["name"], "Preview");
    assert_eq!(state["windows"][1]["open"], false);
    drop(app);

    let identity = Identity::open(directory.join(STATE_FILE_NAME));
    assert_eq!(
        identity.peek("receiver:lunalux-viewer:window/1"),
        Some(program)
    );
    std::fs::remove_dir_all(&directory).ok();
}

#[test]
fn the_page_opens_viewer_and_links_to_its_page() {
    let directory = temp_dir("page");
    let (app, launcher) = start(&directory, &["Viewer 1", "Viewer 2"]);
    let page = serve_for_test(&app);

    let viewer = get(&page, "/api/v1/viewer").expect("the Viewer card answers");
    assert_eq!(viewer["page"], "http://127.0.0.1:7815/");

    let opened = post(&page, "/api/v1/viewer/open", "{}").expect("Open Viewer answers");
    assert_eq!(opened["ok"], true, "{opened}");
    let launched = launcher.launched.lock().unwrap().clone();
    assert_eq!(
        launched,
        [(Binary::Viewer, Vec::<String>::new())],
        "Viewer opens bare, as its icon would — no slot, no stream"
    );

    // The slot doors are gone.
    for path in [
        "/api/v1/slots",
        "/api/v1/slots/show",
        "/api/v1/viewers/open",
        "/api/v1/viewers/ask",
    ] {
        let status = status_of(&page, path);
        assert_eq!(status, Some(404), "{path}");
    }
    std::fs::remove_dir_all(&directory).ok();
}

// ------------------------------------------------------------------ plumbing

fn request(base: &str, path: &str, body: Option<&str>) -> Option<String> {
    let addr = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let request = match body {
        Some(body) => format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        None => format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).ok()?;
    Some(String::from_utf8_lossy(&answer).into_owned())
}

fn status_of(base: &str, path: &str) -> Option<u16> {
    let answer = request(base, path, None)?;
    answer.split_whitespace().nth(1)?.parse().ok()
}

fn get(base: &str, path: &str) -> Option<Value> {
    let answer = request(base, path, None)?;
    serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()
}

fn post(base: &str, path: &str, body: &str) -> Option<Value> {
    let answer = request(base, path, Some(body))?;
    serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()
}
