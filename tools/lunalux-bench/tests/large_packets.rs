//! N-20 (ADR 0035): large packets are a pattern row's setting.
//!
//! A row started with large packets hands `lunalux-pattern` the one
//! 8000-byte budget, is remembered with them for the next launch, and
//! advertises the transport file that says so; a row without them says
//! nothing about its datagram size. And a row routed to a receiver that has
//! not said it takes them cannot turn them on at Apply.
//!
//! No socket and no generator: a fake launcher stands in for
//! `lunalux-pattern` and writes the transport file the real one writes —
//! `MAXUDP=8020` exactly when it was given `--payload-budget 8000`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::demo::{DemoRequest, PatternRequest};
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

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

/// What `lunalux-pattern` writes for `destination`, with `MAXUDP` when its
/// budget makes the datagram bigger than the standard's 1460.
fn sdp_for(destination: &str, budget: Option<&String>) -> String {
    let (group, port) = destination.split_once(':').expect("group:port");
    let max_udp = match budget.and_then(|b| b.parse::<u32>().ok()) {
        Some(budget) if budget + 20 > 1460 => format!(" MAXUDP={};", budget + 20),
        _ => String::new(),
    };
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=large packets\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 96\r\n\
         c=IN IP4 {group}/64\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;{max_udp}\r\n\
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
                let _ = std::fs::write(out, sdp_for(dest, arg(args, "--payload-budget")));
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
    let dir = std::env::temp_dir().join(format!("lunalux-bench-n20-{}-{name}", std::process::id()));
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

/// Every transport file this machine's node advertises for its senders,
/// read the way a controller reads them.
fn advertised(app: &App) -> Vec<String> {
    let node = app.node();
    let version = node.api_versions().last().unwrap();
    let list: Value =
        serde_json::from_str(&node.read(&format!("/x-nmos/node/{version}/senders")).body).unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .map(|sender| {
            let href = sender["manifest_href"].as_str().unwrap();
            node.read(&href[href.find("/x-manifest").unwrap()..]).body
        })
        .collect()
}

fn bars(destination: &str, large_packets: bool) -> DemoRequest {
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
        large_packets,
        tone: None,
    }
}

#[test]
fn a_row_with_large_packets_sends_the_one_size_and_advertises_it() {
    let dir = scratch("row");
    let (app, launched) = start(&dir);

    app.start_demo(0, bars("239.44.7.20:20000", true))
        .expect("no media interface is configured, so no MTU refuses it");
    app.start_demo(1, bars("239.44.7.21:20000", false))
        .expect("a standard row");
    until("both generators to start", || {
        launched.lock().unwrap().len() == 2
    });
    {
        // By destination, not launch order: each row starts on its own
        // thread, and the Linux gate saw row 2's launch land first.
        let launched = launched.lock().unwrap();
        let to = |dest: &str| {
            launched
                .iter()
                .find(|args| arg(args, "--dest").map(String::as_str) == Some(dest))
                .unwrap_or_else(|| panic!("nothing launched to {dest}: {launched:?}"))
        };
        assert_eq!(
            arg(to("239.44.7.20:20000"), "--payload-budget").map(String::as_str),
            Some("8000")
        );
        assert_eq!(arg(to("239.44.7.21:20000"), "--payload-budget"), None);
    }
    until(
        "the node to advertise the large-packet row's MAXUDP",
        || {
            advertised(&app)
                .iter()
                .any(|sdp| sdp.contains("239.44.7.20/64") && sdp.contains("MAXUDP=8020"))
        },
    );
    assert!(
        advertised(&app)
            .iter()
            .filter(|sdp| sdp.contains("239.44.7.21/64"))
            .all(|sdp| !sdp.contains("MAXUDP")),
        "a standard row says nothing about its datagram size"
    );

    // Remembered for the next launch in the page's own shape (N-11).
    let remembered: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("pattern-rows.started.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(remembered["Pattern 1"]["large_packets"], Value::Bool(true));
    assert_eq!(remembered["Pattern 2"]["large_packets"], Value::Bool(false));

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
