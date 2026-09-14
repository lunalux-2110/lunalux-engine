//! G-04's acceptance, end to end: the operator reshapes this machine's
//! *sources* from the Settings panel, and a controller on the network sees
//! the reshape without anything restarting.
//!
//! `viewer_slots.rs` for the other direction, deliberately to the letter —
//! ADR 0024 chose `[sender] rows` to be exactly `[viewer] slots`, so the
//! two properties that file pins are the two this one pins:
//!
//! 1. **A sender exists before it is sending** (M6-07, ADR 0018) — the
//!    machine advertises exactly the rows that were declared, and a row
//!    nobody has started is still a source a controller can route from.
//! 2. **Identity persists per row name** — grow two rows into four and the
//!    two that kept their names keep their UUIDs, so a controller's saved
//!    route from them is still valid. Rename one and it is a new resource.
//!
//! The third property is this brief's own, and is the one an upgrade
//! depends on: a machine carrying G-02's positional `pattern`/`pattern-2`
//! identities comes through with those UUIDs attached to the first two
//! default rows, so no saved route on the network breaks.
//!
//! Everything here runs against a real socket on loopback with no device,
//! no GPU and no generator: the page's own HTTP API drives the settings,
//! and our own `lunalux-nmos` client stands in for the controller.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher};
use lunalux_nmos::{NmosClient, TcpTransport};
use lunalux_nmos_node::STATE_FILE_NAME;

mod support;
use support::serve_for_test;

/// Nothing in this file starts a generator: every property here is about
/// what this machine *advertises*, which is true before anything is
/// sending and is the whole point of declaring senders up front.
struct NeverLaunches;

impl ProcessLauncher for NeverLaunches {
    fn spawn(
        &self,
        _binary: Binary,
        _args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        panic!("nothing in this file starts a process");
    }
}

struct Machine {
    page: String,
    node_port: u16,
    app: Arc<App>,
    directory: PathBuf,
}

impl Machine {
    fn start(name: &str) -> Self {
        Self::start_with_identity(name, None)
    }

    /// `identity` is an identity file to plant beside the settings before
    /// the machine comes up — how this test stands a machine up *as if* it
    /// had been running an older release.
    fn start_with_identity(name: &str, identity: Option<&str>) -> Self {
        let directory = temp_dir(name);
        let config_path = directory.join("config.toml");
        if let Some(text) = identity {
            std::fs::write(config_path.with_file_name(STATE_FILE_NAME), text)
                .expect("plant an identity file");
        }
        let mut config = lunalux_config::Config::default();
        config.bench.results = directory.join("results");
        config.streams.directory = directory.join("streams");
        let node_port = free_port();
        config.node.port = node_port;

        let app = App::new_with_launcher(config, config_path, Arc::new(NeverLaunches));
        let page = serve_for_test(&app);
        lunalux_bench::node::serve(
            app.node(),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), node_port),
            {
                let app = Arc::clone(&app);
                lunalux_bench::node::Actions::receivers(Arc::new(move |change| {
                    app.apply_receiver_change(change)
                }))
            },
        )
        .expect("the node must serve");
        Self {
            page,
            node_port,
            app,
            directory,
        }
    }

    /// A controller looking at this machine from outside — our own
    /// `lunalux-nmos` client, the one written against real hardware.
    fn controller(&self) -> NmosClient<TcpTransport> {
        NmosClient::with_timeout("127.0.0.1", self.node_port, Duration::from_secs(5))
    }

    /// Every source this machine advertises, by the label a controller
    /// reads, paired with its resource id.
    fn advertised(&self) -> Vec<(String, String)> {
        self.controller()
            .senders()
            .expect("this machine's senders must list")
            .into_iter()
            .map(|sender| (sender.label, sender.id))
            .collect()
    }

    /// The Settings panel's own round trip: read what it shows, change one
    /// field, send the whole form back — which is how the browser does it.
    fn save_rows(&self, rows: &str) -> Value {
        let settings = get(&self.page, "/api/settings").expect("the settings panel answers");
        let mut form = settings["settings"].clone();
        form["sender"]["rows"] = Value::String(rows.to_string());
        post(&self.page, "/api/settings/save", &form.to_string()).expect("a save answers")
    }

    /// The cards this machine's own page would draw.
    fn cards(&self) -> Vec<Value> {
        get(&self.page, "/api/demo").expect("the sender panel answers")["senders"]
            .as_array()
            .expect("a list of senders")
            .clone()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

// -------------------------------------------------------------- acceptance

/// The brief's first acceptance criterion: a config with four named rows
/// shows four sender cards and four NMOS senders with machine-qualified
/// labels — and the two rows the operator did not touch are the same
/// resources they were.
#[test]
fn growing_two_rows_into_four_keeps_the_two_that_were_already_there() {
    let machine = Machine::start("reshape");

    // A machine nobody has configured already offers what G-02 shipped,
    // declared before anything is sending (M6-07).
    let before = machine.advertised();
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before
            .iter()
            .any(|(label, _)| label.ends_with(".Pattern 1")),
        "a sender's advertised name says whose machine and which row: {before:?}"
    );
    // ADR 0024 §3: the machine is in front, and it is this machine's node
    // label rather than a hostname (M6-02).
    let machine_label = lunalux_bench::node::machine_label(&machine.app.config());
    assert!(
        before
            .iter()
            .all(|(label, _)| label.starts_with(&format!("{machine_label}."))),
        "{before:?} is not qualified by {machine_label}"
    );

    let saved = machine.save_rows("Pattern 1, Pattern 2, Slate, Grid");
    assert!(saved["error"].is_null(), "{saved}");

    // The reshape is live — nothing restarted, and the node did not have
    // to be rebuilt to advertise it.
    let after = machine.advertised();
    assert_eq!(after.len(), 4, "{after:?}");
    for name in ["Slate", "Grid"] {
        assert!(
            after
                .iter()
                .any(|(label, _)| label.ends_with(&format!(".{name}"))),
            "a controller cannot see the row that was just added: {after:?}"
        );
    }
    // And the page draws one card per row, in the operator's order.
    let names: Vec<String> = machine
        .cards()
        .iter()
        .map(|card| card["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["Pattern 1", "Pattern 2", "Slate", "Grid"]);

    // …and the two the operator did not touch are the same resources they
    // were, so a controller's saved route from them still points at them.
    for (label, id) in &before {
        assert_eq!(
            after.iter().find(|(l, _)| l == label).map(|(_, id)| id),
            Some(id),
            "{label} changed identity when a *different* row was added"
        );
    }

    // Shrinking is the same act in the other direction: a source this
    // machine no longer offers stops being advertised, rather than
    // lingering as something a controller can route from and get nothing.
    assert!(machine.save_rows("Pattern 1")["error"].is_null());
    let smaller = machine.advertised();
    assert_eq!(smaller.len(), 1, "{smaller:?}");
    assert_eq!(smaller[0].1, before[0].1, "the survivor changed identity");

    // And a row that comes back under its old name comes back as itself —
    // the identity file remembers rows nothing is currently offering.
    assert!(machine.save_rows("Pattern 1, Pattern 2")["error"].is_null());
    assert_eq!(
        machine.advertised(),
        before,
        "a row came back as a stranger"
    );
}

/// ADR 0024 §2 keys a row on its name, so this is the deliberate
/// consequence rather than an oversight: a rename is a *new source*, and a
/// controller has to be told. Exactly what renaming a viewer slot does.
#[test]
fn a_renamed_row_is_a_new_source_and_the_old_one_is_gone() {
    let machine = Machine::start("rename");
    let before = machine.advertised();
    let (old_label, old_id) = before[1].clone();

    assert!(machine.save_rows("Pattern 1, Slate")["error"].is_null());

    let after = machine.advertised();
    assert_eq!(after.len(), 2);
    assert!(
        !after.iter().any(|(label, _)| *label == old_label),
        "the row kept its old name after being renamed: {after:?}"
    );
    let slate = after
        .iter()
        .find(|(label, _)| label.ends_with(".Slate"))
        .expect("the new name is advertised");
    assert_ne!(
        slate.1, old_id,
        "a renamed row must be a different resource — a controller's saved \
         route from the old one is not a route from this"
    );
    // The row that was not renamed did not move, which is what makes the
    // rename a statement about one row rather than about the list.
    assert_eq!(after[0], before[0]);
}

/// The brief's second acceptance criterion, and the one an upgrade turns
/// on: a machine that has been running G-02's release has
/// `pattern`/`pattern-2` ids on file and controllers holding routes to
/// them. After the upgrade those same UUIDs are the first two default
/// rows', so every saved route still resolves.
#[test]
fn a_machine_upgrading_from_g02_keeps_the_identities_controllers_have() {
    const SENDER_ONE: &str = "11111111-1111-4111-8111-111111111111";
    const SENDER_TWO: &str = "44444444-4444-4444-8444-444444444444";
    let machine = Machine::start_with_identity(
        "upgrade",
        Some(
            "sender:pattern = 11111111-1111-4111-8111-111111111111\n\
             source:pattern = 22222222-2222-4222-8222-222222222222\n\
             flow:pattern = 33333333-3333-4333-8333-333333333333\n\
             sender:pattern-2 = 44444444-4444-4444-8444-444444444444\n\
             source:pattern-2 = 55555555-5555-4555-8555-555555555555\n\
             flow:pattern-2 = 66666666-6666-4666-8666-666666666666\n",
        ),
    );

    // The ids a controller already has, now answering to the named rows.
    let advertised = machine.advertised();
    assert_eq!(advertised.len(), 2, "{advertised:?}");
    for (name, expected) in [("Pattern 1", SENDER_ONE), ("Pattern 2", SENDER_TWO)] {
        let (_, id) = advertised
            .iter()
            .find(|(label, _)| label.ends_with(&format!(".{name}")))
            .unwrap_or_else(|| panic!("{name} is not advertised: {advertised:?}"));
        assert_eq!(
            id, expected,
            "{name} was given a new identity, so every saved route to it broke"
        );
    }

    // No orphans left on file: the old spellings are gone rather than
    // sitting there holding a UUID that is now in use under another name.
    let written = std::fs::read_to_string(machine.directory.join(STATE_FILE_NAME))
        .expect("the identity file was rewritten");
    for old in ["sender:pattern =", "sender:pattern-2 ="] {
        assert!(
            !written.contains(old),
            "{old:?} was left behind:\n{written}"
        );
    }
    assert!(written.contains("sender:pattern:Pattern 1 ="), "{written}");
    assert!(written.contains("sender:pattern:Pattern 2 ="), "{written}");
}

/// A row list the panel accepts and the file refuses would be a machine
/// that cannot reopen its own settings, so both doors share one parser —
/// and its refusals are sentences about rows, not about slots.
#[test]
fn a_row_list_that_could_not_be_saved_is_refused_in_words() {
    let machine = Machine::start("refusals");
    for (typed, needle) in [
        ("Bars, Bars", "more than one row"),
        ("Bars,,Grid", "has no name"),
    ] {
        let answer = machine.save_rows(typed);
        let message = answer["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{typed:?} was accepted: {answer}"));
        assert!(message.contains(needle), "{typed:?} said {message:?}");
    }
    // Nothing was written down, so the machine still offers what it did.
    assert_eq!(machine.advertised().len(), 2);
    assert_eq!(
        machine.app.config().sender_rows(),
        ["Pattern 1", "Pattern 2"]
    );
}

// ------------------------------------------------------------------ plumbing

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-sender-rows-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A port nothing is using. The node has to be *built* with the port it
/// serves on — the port ends up in every URL it publishes — so binding
/// zero and reading it back afterwards is not open to us.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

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
    let text = String::from_utf8_lossy(&answer);
    let (_, body) = text.split_once("\r\n\r\n")?;
    Some(body.to_string())
}

fn get(base: &str, path: &str) -> Option<Value> {
    serde_json::from_str(&request(base, path, None)?).ok()
}

fn post(base: &str, path: &str, body: &str) -> Option<Value> {
    serde_json::from_str(&request(base, path, Some(body))?).ok()
}
