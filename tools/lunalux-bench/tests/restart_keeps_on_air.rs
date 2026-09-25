//! N-07, Bench's own half: a restart of Bench does not change what is on
//! air here either.
//!
//! ADR 0022's addendum §2 is about the node's host, and Bench *is* the
//! host — so its own viewer slots and its own pattern-sender rows must come
//! back the way a controller left them, exactly as an OBS source does
//! (`crates/lunalux-node-service/tests/loopback.rs` has that half). A
//! controller routes a stream to the Program slot and starts a pattern
//! row; Bench quits — its viewer closes and its generator stops as it
//! goes, which it reports — and a new Bench over the same settings
//! directory opens the same window and starts the same generator, with
//! nobody having asked again.
//!
//! No socket, no window, no generator: the node is driven the way Bench's
//! own server drives it (a request in, each change handed to the App), and
//! a fake launcher stands in for `viewer-dev` and `lunalux-pattern`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use lunalux_bench::app::App;
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=Camera 4\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.4/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

/// What each start of Bench asked to launch: the binary, and the stream
/// descriptions it was handed.
#[derive(Default)]
struct Launched {
    viewers: Vec<Vec<String>>,
    patterns: usize,
}

struct FakeLauncher(Arc<Mutex<Launched>>);

struct FakeProcess;

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        ProcessState::Running
    }
    fn kill(&mut self) {}
}

fn arg<'a>(args: &'a [String], flag: &str) -> Vec<&'a String> {
    args.iter()
        .zip(args.iter().skip(1))
        .filter(|(given, _)| *given == flag)
        .map(|(_, value)| value)
        .collect()
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        let mut launched = self.0.lock().unwrap();
        match binary {
            Binary::Viewer => {
                let descriptions = arg(args, "--sdp")
                    .into_iter()
                    .map(|path| std::fs::read_to_string(path).unwrap_or_default())
                    .collect();
                launched.viewers.push(descriptions);
            }
            Binary::Pattern => {
                // What `lunalux-pattern` does first: write the stream it
                // is sending where Bench asked for it.
                if let Some(out) = arg(args, "--sdp-out").first() {
                    let _ = std::fs::write(out, SDP);
                }
                launched.patterns += 1;
            }
        }
        Ok(Box::new(FakeProcess))
    }
}

/// One start of Bench over the settings in `directory`.
fn start(directory: &Path) -> (Arc<App>, Arc<Mutex<Launched>>) {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    config.viewer.slots = vec!["Program".to_string()];
    let launched = Arc::new(Mutex::new(Launched::default()));
    let app = App::new_with_launcher(
        config,
        directory.join("config.toml"),
        Arc::new(FakeLauncher(Arc::clone(&launched))),
    );
    (app, launched)
}

fn listed(app: &App, kind: &str) -> Vec<String> {
    let answer = app.node().respond(
        "GET",
        &format!("/x-nmos/connection/v1.1/single/{kind}"),
        None,
    );
    serde_json::from_str::<Value>(&answer.response.body)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().trim_end_matches('/').to_string())
        .collect()
}

/// A controller's PATCH, and Bench's server's half of it: every change it
/// produces handed to the App.
fn patch(app: &App, kind: &str, id: &str, body: Value) {
    let answer = app.node().respond(
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/{kind}/{id}/staged"),
        Some(&body.to_string()),
    );
    assert!(
        (200..300).contains(&answer.response.status),
        "{}",
        answer.response.body
    );
    for change in &answer.changes {
        app.apply_receiver_change(change);
    }
    for change in &answer.sender_changes {
        app.apply_sender_change(change);
    }
}

/// Waits for a launch: a slot opens its window on a thread of its own.
fn until(what: &str, launched: &Mutex<Launched>, done: impl Fn(&Launched) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if done(&launched.lock().unwrap()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

fn shows(launched: &Launched, sdp: &str) -> bool {
    launched
        .viewers
        .last()
        .is_some_and(|descriptions| descriptions.iter().any(|d| d == sdp))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-bench-n07-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_restarted_bench_puts_its_own_slots_and_rows_back_on_air() {
    let dir = scratch("own");

    // The first Bench: a controller routes a stream to the Program slot
    // and starts a pattern row.
    let (first, launched) = start(&dir);
    let receiver = listed(&first, "receivers")
        .into_iter()
        .next()
        .expect("the Program slot is a destination");
    patch(
        &first,
        "receivers",
        &receiver,
        json!({
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        }),
    );
    let sender = listed(&first, "senders")
        .into_iter()
        .next()
        .expect("a pattern row is a source");
    patch(
        &first,
        "senders",
        &sender,
        json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } }),
    );
    until("the first Bench to open the slot", &launched, |l| {
        shows(l, SDP)
    });
    until("the first Bench to start the row", &launched, |l| {
        l.patterns == 1
    });

    // Quitting: the window and the generator go with the process, and
    // Bench says so — which is not a controller unrouting anything.
    for state in first.node().receiver_states() {
        first.node().receiver_closed(&state.key);
    }
    for state in first.node().sender_states() {
        first.node().sender_transmitting(&state.key, false);
    }
    drop(first);

    // The second Bench, same settings directory. Its first tick hands it
    // what was on air; nobody has asked again.
    let (second, launched) = start(&dir);
    second.reconcile_receivers();

    until(
        "the Program slot to open on the same stream",
        &launched,
        |l| shows(l, SDP),
    );
    until("the pattern row to start again", &launched, |l| {
        l.patterns == 1
    });
    let program = second
        .node()
        .receiver_states()
        .into_iter()
        .next()
        .expect("the slot");
    assert!(program.receiving);
    assert_eq!(program.destination, Some(("239.21.10.4".to_string(), 5004)));
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// N-09: a **scheduled** activation reaches Bench's own slot and row even
/// when something inside Bench reads the node as it comes due.
///
/// The node carries out a due activation for whoever reads it first. The
/// registrar re-reads this machine's node on every tick
/// (`lunalux_bench::node::resource_set`) and has no use for a route — so
/// before N-09 a controller's activation that came due during that read
/// was done *on the node* and then dropped: the node said routed, and no
/// window opened. Bench's own timer must be the one that acts on it.
#[test]
fn a_scheduled_activation_reaches_bench_even_if_the_advertiser_reads_first() {
    let dir = scratch("scheduled");
    let (app, launched) = start(&dir);
    let receiver = listed(&app, "receivers")
        .into_iter()
        .next()
        .expect("the Program slot is a destination");
    let sender = listed(&app, "senders")
        .into_iter()
        .next()
        .expect("a pattern row is a source");

    // A few hundred milliseconds out, so neither request carries out the
    // other's: every request to the node first does whatever is due.
    let soon = json!({ "mode": "activate_scheduled_relative", "requested_time": "0:300000000" });
    patch(
        &app,
        "receivers",
        &receiver,
        json!({
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": soon,
        }),
    );
    patch(
        &app,
        "senders",
        &sender,
        json!({ "master_enable": true, "activation": soon }),
    );

    std::thread::sleep(std::time::Duration::from_millis(400));
    // Due now. The advertiser's tick lands first…
    let _ = lunalux_bench::node::resource_set(&app.node());
    // …then Bench's own.
    app.reconcile_receivers();

    until("the Program slot to open on the stream", &launched, |l| {
        shows(l, SDP)
    });
    until("the pattern row to start", &launched, |l| l.patterns == 1);
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
