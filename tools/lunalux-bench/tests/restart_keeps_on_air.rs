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
//! a fake launcher stands in for `viewer-dev` and `lunalux-pattern`. The
//! window's own half — asking Bench what its slot should show (V-05) — is
//! played by the test, through the same `App` call the page's route makes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use lunalux_bench::app::App;
use lunalux_bench::demo::{DemoRequest, PatternRequest};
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

/// What each start of Bench asked to launch: the slot each window was
/// opened for, and how many generators.
#[derive(Default)]
struct Launched {
    viewers: Vec<String>,
    patterns: usize,
    /// Each `lunalux-pattern`'s command line, in launch order (N-11).
    pattern_args: Vec<Vec<String>>,
    /// Refuse to launch `lunalux-pattern`, the way a machine with no
    /// built generator does (N-11).
    refuse_patterns: bool,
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
                let slot = arg(args, "--slot").first().map(|s| s.to_string());
                launched.viewers.push(slot.unwrap_or_default());
            }
            Binary::Pattern if launched.refuse_patterns => {
                return Err("lunalux-pattern is not installed on this machine".to_string());
            }
            Binary::Pattern => {
                // What `lunalux-pattern` does first: write the stream it
                // is sending where Bench asked for it.
                if let Some(out) = arg(args, "--sdp-out").first() {
                    let _ = std::fs::write(out, SDP);
                }
                launched.patterns += 1;
                launched.pattern_args.push(args.to_vec());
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
    let answer = app
        .node()
        .read(&format!("/x-nmos/connection/v1.1/single/{kind}"));
    serde_json::from_str::<Value>(&answer.body)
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

/// N-11's shape of the same wait: the condition reads the launched set
/// under its lock each time round.
fn until_launched(what: &str, launched: &Mutex<Launched>, done: impl Fn(&Launched) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if done(&launched.lock().unwrap()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

/// Waits for something that happens on Bench's own timer.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("waited ten seconds for {what}");
}

/// A window was opened for Program, and — asked the way that window asks
/// (V-05) — Program is showing `sdp`.
fn shows(app: &App, launched: &Mutex<Launched>, sdp: &str) -> bool {
    launched.lock().unwrap().viewers.last().map(String::as_str) == Some("Program")
        && app
            .ask_viewer("Program", 4242, None, None)
            .is_ok_and(|asked| asked.answer.feed.is_some_and(|feed| feed.sdp == sdp))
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
    until("the first Bench to open the slot", || {
        shows(&first, &launched, SDP)
    });
    until("the first Bench to start the row", || {
        launched.lock().unwrap().patterns == 1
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

    // The second Bench, same settings directory. Its ticks hand it what
    // was on air; nobody has asked again. The window waits out the startup
    // grace (V-05), which is a window from before the restart's chance to
    // claim its slot first — this test has none, so one is opened.
    let (second, launched) = start(&dir);
    until("the Program slot to open on the same stream", || {
        second.reconcile_receivers();
        shows(&second, &launched, SDP)
    });
    until("the pattern row to start again", || {
        launched.lock().unwrap().patterns == 1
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
    // …then Bench's own, which keeps ticking: a window this early in
    // Bench's life waits out the startup grace (V-05).
    until("the Program slot to open on the stream", || {
        app.reconcile_receivers();
        shows(&app, &launched, SDP)
    });
    until("the pattern row to start", || {
        launched.lock().unwrap().patterns == 1
    });
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What an operator picks on the page: not the controller's default
/// picture, so a restart that fell back to the default would show.
fn page_request() -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Grid {
            pitch: Some(64),
            scroll: Some(3),
        },
        width: 1280,
        height: 720,
        rate: 50,
        moving: false,
        group_index: 0,
        destination: None,
        channel: String::new(),
        watch: false,
        payload_budget: None,
        tone: None,
    }
}

/// The picture half of a pattern's command line — everything before the
/// per-run paths (`--dest`, `--sdp-out`, …), which differ every launch.
fn picture(args: &[String]) -> Vec<String> {
    args.iter()
        .take_while(|arg| *arg != "--dest")
        .cloned()
        .collect()
}

/// N-11, the bench-day finding (2026-09-26, 5c): a row the operator
/// started **from the page** comes back after Bench restarts.
///
/// N-07 remembers only a controller's activations, on purpose, and the
/// page's Start is not one. When Connections then routes that row to an
/// OBS source, it finds the row already sending and does not switch it on
/// again, so no controller activation is recorded for the sender at all.
/// The route came back and the row did not. OBS went black after 2 s.
#[test]
fn a_row_started_from_the_page_is_sending_again_after_bench_restarts() {
    let dir = scratch("page-started");

    let (first, launched) = start(&dir);
    first
        .start_demo(0, page_request())
        .expect("the page can start row 1");
    until_launched("the first Bench to start the row", &launched, |l| {
        l.patterns == 1
    });
    let asked = picture(&launched.lock().unwrap().pattern_args[0]);

    // Quitting: the generator goes with the process, and Bench says so.
    for state in first.node().sender_states() {
        first.node().sender_transmitting(&state.key, false);
    }
    drop(first);

    let (second, launched) = start(&dir);
    second.reconcile_receivers();
    until_launched("the pattern row to start again", &launched, |l| {
        l.patterns == 1
    });
    assert_eq!(
        picture(&launched.lock().unwrap().pattern_args[0]),
        asked,
        "the row came back with a different picture from the one the operator started"
    );
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The other half of the same rule: a row somebody *stopped* stays
/// stopped. Only a deliberate stop forgets — the page's Stop here, a
/// controller's disable below — never Bench quitting.
#[test]
fn a_row_stopped_on_purpose_stays_stopped_after_bench_restarts() {
    let dir = scratch("page-stopped");

    let (first, launched) = start(&dir);
    first
        .start_demo(0, page_request())
        .expect("the page can start row 1");
    until_launched("the first Bench to start the row", &launched, |l| {
        l.patterns == 1
    });
    first.stop_demo(0);
    drop(first);

    let (second, launched) = start(&dir);
    second.reconcile_receivers();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        launched.lock().unwrap().patterns,
        0,
        "a row the operator stopped was started again by a restart"
    );
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A controller switching a row off is a deliberate stop too.
#[test]
fn a_row_a_controller_switched_off_stays_off_after_bench_restarts() {
    let dir = scratch("controller-stopped");

    let (first, launched) = start(&dir);
    first
        .start_demo(0, page_request())
        .expect("the page can start row 1");
    until_launched("the first Bench to start the row", &launched, |l| {
        l.patterns == 1
    });
    let sender = listed(&first, "senders")
        .into_iter()
        .next()
        .expect("a pattern row is a source");
    patch(
        &first,
        "senders",
        &sender,
        json!({ "master_enable": false, "activation": { "mode": "activate_immediate" } }),
    );
    drop(first);

    let (second, launched) = start(&dir);
    second.reconcile_receivers();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        launched.lock().unwrap().patterns,
        0,
        "a row a controller switched off was started again by a restart"
    );
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// N-11: a row that cannot start again is **advertised as not sending**.
/// A controller routed and started it before the restart, so N-07's
/// memory switches it on at registration; if the generator then cannot
/// be launched, the node must stop saying it is sending — that claim is
/// what made Connections say "receiving" over a black OBS source.
#[test]
fn a_row_that_cannot_start_again_is_not_advertised_as_sending() {
    let dir = scratch("cannot-start");

    let (first, launched) = start(&dir);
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
    until_launched("the first Bench to start the row", &launched, |l| {
        l.patterns == 1
    });
    drop(first);

    let (second, launched) = start(&dir);
    launched.lock().unwrap().refuse_patterns = true;
    second.reconcile_receivers();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let sending = second
            .node()
            .sender_states()
            .into_iter()
            .find(|state| state.key == "pattern:Pattern 1")
            .expect("row 1")
            .transmitting;
        if !sending {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "row 1 could not start and is still advertised as sending"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
        second.reconcile_receivers();
    }
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}
