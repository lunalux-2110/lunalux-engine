//! UI-05: the multicast group is the operator's to choose.
//!
//! The owner, at the bench on 2026-09-26: *"I need the ability to
//! arbitrarily define the multicast IP."* A pattern row started on a group
//! nobody configured sends there and advertises it, and a second row asked
//! for the same group — any port of it (ADR 0037) — is refused by name
//! rather than started into the first one's stream, unless the operator
//! says to use it anyway.
//!
//! No socket and no generator: a fake launcher stands in for
//! `lunalux-pattern` and writes the transport file the real one would, for
//! whatever `--dest` it was given.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::demo::{DemoRequest, PatternRequest};
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

/// Every `lunalux-pattern` command line, in launch order.
type Launched = Arc<Mutex<Vec<Vec<String>>>>;

struct FakeLauncher(Launched);

struct FakeProcess;

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        ProcessState::Running
    }
    fn kill(&mut self) {}
}

fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter()
        .zip(args.iter().skip(1))
        .find(|(given, _)| *given == flag)
        .map(|(_, value)| value)
}

/// The transport file `lunalux-pattern` writes for `destination`.
fn sdp_for(destination: &str) -> String {
    let (group, port) = destination.split_once(':').expect("group:port");
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=typed group\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 96\r\n\
         c=IN IP4 {group}/64\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
         a=mediaclk:direct=0\r\n"
    )
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        if binary == Binary::Pattern {
            if let (Some(out), Some(dest)) = (arg(args, "--sdp-out"), arg(args, "--dest")) {
                let _ = std::fs::write(out, sdp_for(dest));
            }
            self.0.lock().unwrap().push(args.to_vec());
        }
        Ok(Box::new(FakeProcess))
    }
}

fn start(directory: &Path) -> (Arc<App>, Launched) {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    let launched: Launched = Arc::default();
    let app = App::new_with_launcher(
        config,
        directory.join("config.toml"),
        Arc::new(FakeLauncher(Arc::clone(&launched))),
    );
    (app, launched)
}

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("lunalux-bench-ui05-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

/// Whether any sender on the node advertises `group` in its transport
/// file — read the way a controller reads it.
fn advertises(app: &App, group: &str) -> bool {
    let node = app.node();
    let version = node.api_versions().last().unwrap();
    let list: Value =
        serde_json::from_str(&node.read(&format!("/x-nmos/node/{version}/senders")).body).unwrap();
    list.as_array().unwrap().iter().any(|sender| {
        let href = sender["manifest_href"].as_str().unwrap();
        let path = &href[href.find("/x-manifest").unwrap()..];
        node.read(path).body.contains(group)
    })
}

fn bars_to(destination: &str) -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Bars { level: 100 },
        width: 1920,
        height: 1080,
        rate: 60,
        moving: false,
        use_anyway: false,
        destination: Some(destination.parse().unwrap()),
        channel: String::new(),
        watch: false,
        large_packets: false,
        tone: None,
    }
}

#[test]
fn a_typed_group_is_where_the_row_sends_and_a_second_row_cannot_take_it() {
    let dir = scratch("typed");
    let (app, launched) = start(&dir);

    // Nowhere near the send range (239.21.10.1 x 16): the owner's own
    // per-machine convention, and a port of their choosing.
    app.start_demo(0, bars_to("239.44.7.19:20000"))
        .expect("any multicast group can be typed");
    until("the generator to start", || {
        !launched.lock().unwrap().is_empty()
    });
    assert_eq!(
        arg(&launched.lock().unwrap()[0], "--dest").map(String::as_str),
        Some("239.44.7.19:20000")
    );
    until("the node to advertise the typed group", || {
        advertises(&app, "239.44.7.19/64")
    });

    // The second row on the same group and port: refused, and named.
    let refused = app
        .start_demo(1, bars_to("239.44.7.19:20000"))
        .expect_err("two generators on one group and port are one broken stream");
    assert!(refused.contains("is in use by"), "{refused}");
    assert!(refused.contains("Pattern 1"), "{refused}");
    assert_eq!(launched.lock().unwrap().len(), 1, "nothing else started");

    // ADR 0037: a group is one source, whatever ports it carries — another
    // port of it is refused too.
    let refused = app
        .start_demo(1, bars_to("239.44.7.19:20002"))
        .expect_err("another port of a taken group");
    assert!(refused.contains("Pattern 1"), "{refused}");

    // Unless the operator says they mean it: legal, deliberate, never
    // silent.
    let mut anyway = bars_to("239.44.7.19:20002");
    anyway.use_anyway = true;
    app.start_demo(1, anyway).expect("used anyway");
    until("the second generator", || {
        launched.lock().unwrap().len() == 2
    });

    // A row restarted on the group it already sends on is not a clash
    // with itself (the page's Apply, UI-04) — nor with the row that was
    // told to use it anyway.
    app.apply_demo(0, bars_to("239.44.7.19:20000"))
        .expect("Apply on the row's own group");

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR 0037: the site keeps groups for senders that do not advertise; a
/// row is refused one, and says the setting.
#[test]
fn a_reserved_group_is_refused_and_says_so() {
    let dir = scratch("reserved");
    let mut config = lunalux_config::Config::default();
    config.bench.results = dir.join("results");
    config.send.reserved = lunalux_config::parse_reserved_list("239.10.10.0/24").unwrap();
    let launched: Launched = Arc::default();
    let app = App::new_with_launcher(
        config,
        dir.join("config.toml"),
        Arc::new(FakeLauncher(Arc::clone(&launched))),
    );
    let refused = app
        .start_demo(0, bars_to("239.10.10.7:5004"))
        .expect_err("reserved");
    assert!(
        refused.contains("reserved in Settings (239.10.10.0-239.10.10.255)"),
        "{refused}"
    );
    // Its own group is never re-checked, whatever else is true.
    let mut own = bars_to("239.21.10.1:5004");
    own.destination = None;
    app.start_demo(0, own).expect("a row's own group");
    until("the generator", || !launched.lock().unwrap().is_empty());
    assert_eq!(
        arg(&launched.lock().unwrap()[0], "--dest").map(String::as_str),
        Some("239.21.10.1:5004")
    );
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// ADR 0037 (N-29): a row added in Settings is offered the first free
/// group of the site's pool — clear of every row this machine has — and an
/// app asking the node service hears who has a group.
#[test]
fn a_new_row_is_offered_a_free_group_and_the_node_service_names_who_has_one() {
    let dir = scratch("new-row");
    let (app, _launched) = start(&dir);

    // The same Save adds a third row and reserves .3.
    let mut config = app.config();
    config.sender.rows = vec!["Pattern 1".into(), "Pattern 2".into(), "Pattern 3".into()];
    config.send.reserved = lunalux_config::parse_reserved_list("239.21.10.3").unwrap();
    app.save_settings(config).expect("a third row");
    let third = app.sender_row(2).expect("three rows");
    assert_eq!(
        app.row_group(&third),
        "239.21.10.4:5004".parse().unwrap(),
        "the first group of the pool nothing has: .1 and .2 are the other rows', .3 is reserved"
    );
    let rows = app.sender_rows();
    assert_eq!(
        app.row_group(&rows[0]),
        "239.21.10.1:5004".parse().unwrap(),
        "an existing row keeps its group through a Save"
    );

    // The door an app on this machine asks through.
    let service = app.node_service();
    let answer = service.respond(
        "POST",
        "/node-service/v1/group-check",
        Some(r#"{"group":"239.21.10.2:5004","for":"OBS"}"#),
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(answer.body["free"], false);
    assert!(
        answer.body["sentence"]
            .as_str()
            .unwrap()
            .contains("Pattern 2"),
        "{}",
        answer.body
    );
    let offered = service.respond(
        "POST",
        "/node-service/v1/group-suggest",
        Some(r#"{"for":"OBS","count":2}"#),
    );
    assert_eq!(
        offered.body["groups"],
        serde_json::json!(["239.21.10.5:5004", "239.21.10.6:5004"]),
        "{}",
        offered.body
    );
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// R-41 (UI-05): a group typed on a row that is not sending is kept — the
/// page's change sends what the card is set to — and a restart (a fresh
/// engine on the same settings) shows it again. Keeping it starts nothing,
/// and the row still advertises its own group until it is started there.
/// (A sending row refuses: Apply changes it. Not driven here — with no
/// network interface a test row fails just after it starts.)
#[test]
fn an_idle_rows_typed_group_is_kept_across_a_restart() {
    let dir = scratch("idle-typed");
    let (app, launched) = start(&dir);
    let row = app.sender_rows()[0].clone();
    let own = app.row_group(&row);
    app.set_demo(0, bars_to("239.21.155.1:5004"))
        .expect("an idle row's settings are kept");
    assert!(
        launched.lock().unwrap().is_empty(),
        "keeping it started nothing"
    );
    assert_eq!(
        app.row_group(&row),
        own,
        "the row's own group moves only at Start"
    );
    drop(app);

    let (again, launched) = start(&dir);
    let kept = again
        .row_settings(&row.name)
        .expect("still set after a restart");
    assert_eq!(kept.destination, Some("239.21.155.1:5004".parse().unwrap()));
    assert!(launched.lock().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
