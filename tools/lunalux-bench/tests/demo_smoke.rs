//! The Test Pattern Sender end to end, headless (M4-11, renamed at M6-07):
//! a continuous `lunalux-pattern` sender started from the browser or by a
//! controller over IS-05, patched onto the box's receiver, and torn down —
//! over the same HTTP API the page uses, driven through a fake
//! [`lunalux_bench::launcher::ProcessLauncher`] instead of a real sender
//! process, the same seam `tests/watch_smoke.rs` drives for the viewer.
//!
//! The scenarios here are the failure-honesty list the brief asks for
//! (pattern binary missing, nothing arriving, the box refusing the patch —
//! covered already by `tests/receiver_patch.rs`'s device fixture — and the
//! sender dying on its own) plus the happy path: start, go live with the
//! sender's own counters showing, and stop cleanly.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

mod support;
use support::{free_port, serve_for_test, serve_node_for_test, wait_until};

const RECEIVER_ID: &str = "77777777-6666-5555-4444-333333333333";
/// The device that receiver belongs to. IS-05 is a property of a device,
/// not of a node, so a receiver with no device is a receiver with nowhere
/// to send a routing change (M6-05).
const DEVICE_ID: &str = "22222222-3333-4444-5555-666666666666";

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-demo-smoke-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// --------------------------------------------------------------- the device
// The same shape `tests/receiver_patch.rs` uses — kept as its own copy here
// rather than shared, the convention this project's other smoke tests
// already follow.

#[derive(Default)]
struct ReceiverState {
    enabled: bool,
    destination: Option<(String, u16)>,
}

struct ReceiverDevice {
    port: u16,
    listener: Arc<TcpListener>,
    running: Arc<AtomicBool>,
    state: Arc<Mutex<ReceiverState>>,
}

impl ReceiverDevice {
    fn start() -> Self {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let port = listener.local_addr().unwrap().port();
        let running = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new(ReceiverState::default()));
        let thread_listener = Arc::clone(&listener);
        let thread_running = Arc::clone(&running);
        let thread_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in thread_listener.incoming() {
                if !thread_running.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let mut lines = request.split("\r\n");
                let first_line = lines.next().unwrap_or_default().to_string();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
                let (kind, response_body) = answer(&method, &path, body, port, &thread_state);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{response_body}",
                        response_body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self {
            port,
            listener,
            running,
            state,
        }
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.listener.local_addr().unwrap());
    }
}

fn answer(
    method: &str,
    path: &str,
    body: &str,
    port: u16,
    state: &Arc<Mutex<ReceiverState>>,
) -> (&'static str, String) {
    // Where this device says its connection API is. A controller has read
    // this rather than assumed it since M6-05, so a fake device that does
    // not publish it is a device nothing can be patched onto — which is
    // the right behaviour, and the reason this arm exists.
    if path.ends_with("/devices") {
        return (
            "application/json",
            format!(
                r#"[{{"id":"{DEVICE_ID}","label":"SDI","controls":[
                    {{"type":"urn:x-nmos:control:sr-ctrl/v1.1",
                      "href":"http://127.0.0.1:{port}/x-nmos/connection/v1.1",
                      "authorization":false}}]}}]"#
            ),
        );
    }
    if path.ends_with("/receivers") {
        return (
            "application/json",
            format!(
                r#"[{{"id":"{RECEIVER_ID}","description":"SDI 1","label":"SDI 1",
                     "device_id":"{DEVICE_ID}"}}]"#
            ),
        );
    }
    if method == "PATCH" && path.contains("/receivers/") && path.ends_with("/staged") {
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let mut guard = state.lock().unwrap();
        if let Some(enable) = parsed.get("master_enable").and_then(Value::as_bool) {
            guard.enabled = enable;
        }
        if let Some(sdp) = parsed
            .get("transport_file")
            .and_then(|t| t.get("data"))
            .and_then(Value::as_str)
        {
            if let Ok(outcome) = lunalux_sdp::parse(sdp) {
                if let Some(dest) = lunalux_nmos::StreamFormat::from_sdp(sdp, &outcome.description)
                    .and_then(|f| f.destination)
                {
                    guard.destination = Some((dest.ip, dest.port));
                }
            }
        }
        return ("application/json", "{}".to_string());
    }
    if method == "PATCH" && path.contains("/receivers/") && path.ends_with("/active") {
        // Only ever used here to disconnect (master_enable: false), the
        // same route `App::disconnect_receiver` PATCHes directly.
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if let Some(enable) = parsed.get("master_enable").and_then(Value::as_bool) {
            state.lock().unwrap().enabled = enable;
        }
        return ("application/json", "{}".to_string());
    }
    if path.contains("/receivers/") && (path.ends_with("/active") || path.ends_with("/staged")) {
        let guard = state.lock().unwrap();
        let (ip, port) = guard
            .destination
            .clone()
            .map(|(ip, port)| (ip, port.to_string()))
            .unwrap_or_else(|| ("null".to_string(), "\"auto\"".to_string()));
        let ip_json = if ip == "null" {
            "null".to_string()
        } else {
            format!("\"{ip}\"")
        };
        return (
            "application/json",
            format!(
                r#"{{"master_enable":{},"transport_params":[
                    {{"multicast_ip":{ip_json},"destination_port":{port}}}]}}"#,
                guard.enabled
            ),
        );
    }
    ("application/json", "{}".to_string())
}

fn sdp_for(ip: &str, port: u16) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 {ip}\r\ns=lunalux-pattern\r\nt=0 0\r\n\
         m=video {port} RTP/AVP 96\r\nc=IN IP4 {ip}\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=320; height=64; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
         TP=2110TPN;\r\na=mediaclk:direct=0\r\n"
    )
}

// -------------------------------------------------------------- the launcher

/// Stands in for `lunalux-pattern`: writes the SDP `--sdp-out` names,
/// optionally sends real UDP datagrams to `--dest` (so `arrival::sample`
/// finds something), optionally emits `--json`-shaped stats lines, and
/// optionally "crashes" on its own after a delay — everything a fake needs
/// to drive every path `demo.rs`'s `run()` takes without a real sender.
struct FakeLauncher {
    fails_to_build: Option<String>,
    sends_packets: bool,
    dies_after: Option<Duration>,
    spawned: Arc<AtomicUsize>,
    /// Every command line this launcher was given, in order — how a test
    /// asks *where* a generator was pointed, which is the question two
    /// senders on two groups makes worth asking (G-02).
    args: Arc<Mutex<Vec<Vec<String>>>>,
    /// How many of the processes it started are still running. `spawned`
    /// counts starts; this counts *survivors*, which is the only way to
    /// ask whether a restart left the previous generator alive.
    processes_alive: Arc<AtomicUsize>,
}

impl FakeLauncher {
    fn new(sends_packets: bool) -> Self {
        Self {
            fails_to_build: None,
            sends_packets,
            dies_after: None,
            spawned: Arc::new(AtomicUsize::new(0)),
            args: Arc::new(Mutex::new(Vec::new())),
            processes_alive: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            fails_to_build: Some(message.to_string()),
            ..Self::new(false)
        }
    }

    fn dying_after(delay: Duration) -> Self {
        Self {
            dies_after: Some(delay),
            ..Self::new(true)
        }
    }

    /// Where each generator was told to send, in spawn order.
    fn destinations(&self) -> Vec<String> {
        self.args
            .lock()
            .unwrap()
            .iter()
            .filter_map(|args| arg_value(args, "--dest").map(str::to_string))
            .collect()
    }
}

struct FakeProcess {
    sending: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    exit_code: Arc<Mutex<Option<i32>>>,
    /// The launcher's survivor count, decremented exactly once however
    /// this process ends.
    alive: Arc<AtomicUsize>,
}

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        if self.exited.load(Ordering::Relaxed) {
            ProcessState::Exited {
                code: *self.exit_code.lock().unwrap(),
            }
        } else {
            ProcessState::Running
        }
    }
    fn kill(&mut self) {
        self.sending.store(false, Ordering::Relaxed);
        if !self.exited.swap(true, Ordering::Relaxed) {
            self.alive.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        assert_eq!(
            binary,
            Binary::Pattern,
            "this fake only stands in for the pattern sender"
        );
        if let Some(message) = &self.fails_to_build {
            return Err(message.clone());
        }
        self.spawned.fetch_add(1, Ordering::Relaxed);
        self.args.lock().unwrap().push(args.to_vec());

        let sdp_out = arg_value(args, "--sdp-out").expect("no --sdp-out in the args");
        let dest = arg_value(args, "--dest").expect("no --dest in the args");
        let addr: SocketAddr = dest.parse().expect("a real address:port");
        std::fs::write(sdp_out, sdp_for(&addr.ip().to_string(), addr.port())).unwrap();

        let sending = Arc::new(AtomicBool::new(true));
        let exited = Arc::new(AtomicBool::new(false));
        let exit_code = Arc::new(Mutex::new(None));
        self.processes_alive.fetch_add(1, Ordering::Relaxed);

        if self.sends_packets {
            let sending = Arc::clone(&sending);
            std::thread::spawn(move || {
                // No sleep between sends, deliberately: `arrival::sample`'s
                // own `unicast_traffic_is_counted_without_a_join` test uses
                // exactly this tight-loop shape and is reliable on every
                // runner this project uses, including GitHub's shared macOS
                // ones. R-09: this loop used to `sleep(200µs)` between
                // sends, which is far below what a virtualized scheduler's
                // timer resolution can reliably honor — on a real
                // GitHub-hosted macOS runner that rounded up to something
                // coarse enough to push the achieved rate under
                // `arrival::ARRIVING_THRESHOLD`, so every demo_smoke.rs
                // test needing "live" failed with "no video ever arrived"
                // even fully isolated from every other test (confirmed by
                // serializing this file's tests against each other, which
                // did not help — ruling out cross-test contention).
                let socket = UdpSocket::bind("127.0.0.1:0").expect("a sending socket");
                while sending.load(Ordering::Relaxed) {
                    let _ = socket.send_to(&[0u8; 256], addr);
                }
            });
        }
        {
            let sending = Arc::clone(&sending);
            std::thread::spawn(move || {
                let mut frames: u64 = 0;
                while sending.load(Ordering::Relaxed) {
                    frames += 60;
                    on_stdout(format!(
                        r#"{{"elapsed_s":1.0,"name":"lunalux-pattern","frames_sent":{frames},
                        "frames_dropped":0,"slots_skipped":0,"packets_queued":100,
                        "payload_bytes":1000,"tx_packets":100,"tx_drops":0,
                        "tx_packets_late":0,"rtcp_reports":1,"rtcp_dropped":0,
                        "unexplained_drops":false}}"#
                    ));
                    std::thread::sleep(Duration::from_millis(150));
                }
            });
        }
        if let Some(delay) = self.dies_after {
            let sending = Arc::clone(&sending);
            let exited = Arc::clone(&exited);
            let exit_code = Arc::clone(&exit_code);
            let alive = Arc::clone(&self.processes_alive);
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                sending.store(false, Ordering::Relaxed);
                *exit_code.lock().unwrap() = Some(1);
                if !exited.swap(true, Ordering::Relaxed) {
                    alive.fetch_sub(1, Ordering::Relaxed);
                }
            });
        }

        Ok(Box::new(FakeProcess {
            sending,
            exited,
            exit_code,
            alive: Arc::clone(&self.processes_alive),
        }))
    }
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

// ------------------------------------------------------------------ harness

/// `wait_until(...).expect(context)`, but with the demo's own last-known
/// state in the panic — R-09's diagnostic for "where did the time actually
/// go" on a run whose failure this test harness cannot otherwise show:
/// `DemoState::message`/`log` say which step the demo was on when the
/// budget ran out, rather than leaving a bare timeout to guess from.
fn expect_phase<T>(page: &str, result: Option<T>, context: &str) -> T {
    result.unwrap_or_else(|| {
        let last = get(page, "/api/v1/demo");
        panic!("{context}; last /api/v1/demo was {last:?}");
    })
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

/// One sender row's state, out of `/api/v1/demo`'s list of them (G-02).
/// `Value::Null` for a row nothing has ever been started in, which is how
/// the page reads it too.
fn sender_state(page: &str, row: usize) -> Option<Value> {
    let demo = get(page, "/api/v1/demo")?;
    Some(demo["senders"][row]["state"].clone())
}

fn post(base: &str, path: &str, body: &str) -> Option<Value> {
    serde_json::from_str(&request(base, path, Some(body))?).ok()
}

/// The fake launcher's traffic is on the wire within microseconds on an
/// idle machine — real `lunalux-pattern`'s `ArrivalBudget::production` (up
/// to 8s of patience for a `cargo build`'s process startup) would only cost
/// this suite real wall-clock seconds it has no reason to spend (R-09).
///
/// `sample` is 500ms rather than something tighter: a first attempt at
/// 200ms (`10 * 200ms` = 2s worst case) reproducibly failed on a real
/// GitHub macOS runner with the fake sender's own packets never
/// accumulating past `arrival::ARRIVING_THRESHOLD` inside the window — this
/// suite runs all five of its tests concurrently, and up to three of them
/// are sending real loopback UDP at once, which a shared, contended runner
/// evidently cannot always schedule through in 200ms. 500ms held up; still
/// a fraction of production's patience, and still several attempts, so
/// `a_sender_with_nothing_arriving_is_reported_honestly` genuinely
/// exercises retrying rather than giving up after one sample.
const TEST_ARRIVAL_BUDGET: lunalux_bench::demo::ArrivalBudget =
    lunalux_bench::demo::ArrivalBudget {
        sample: Duration::from_millis(500),
        attempts: 10,
    };

fn start_app(device: &ReceiverDevice, launcher: Arc<FakeLauncher>) -> Arc<lunalux_bench::app::App> {
    let results = temp_dir("results");
    lunalux_bench::app::App::new_with_launcher_and_demo_arrival_budget(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
        TEST_ARRIVAL_BUDGET,
    )
}

/// This machine's send range is a single unicast "group" on loopback: a
/// real multicast join is not what this test is proving, and unicast
/// datagrams count in `arrival::sample` exactly the same way (its own
/// tests already establish that).
fn test_config(device_port: u16, results: &std::path::Path) -> lunalux_config::Config {
    let mut config = lunalux_config::Config::default();
    config.device.address = "127.0.0.1".into();
    config.device.port = device_port;
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.to_path_buf();
    config.send.groups = lunalux_config::MulticastRange {
        first_group: Ipv4Addr::new(127, 0, 0, 1),
        last_group: Ipv4Addr::new(127, 0, 0, 16),
        port: free_port(),
    };
    config
}

/// This machine's loopback interface name — `lo0` on Darwin, `lo` on Linux
/// (R-10): discovered at runtime instead of assumed, so this suite passes
/// on every OS `lunalux_net::list_interfaces` supports.
fn loopback_interface_name() -> String {
    lunalux_net::list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this machine has a loopback interface")
        .name
}

fn start_demo_body() -> &'static str {
    r#"{"pattern":"bars","level":100,"width":320,"height":64,"rate":60,
        "moving":false,"channel":"SDI 1","watch":false}"#
}

/// A Start for one named sender row, with that row's own pattern, on its
/// own group (N-29: a row's group is the row's, so the page names none).
fn start_row_body(row: usize, pattern: &str) -> String {
    format!(
        r#"{{"sender":{row},"pattern":"{pattern}","level":100,"pitch":0,"scroll":null,
            "width":320,"height":64,"rate":60,"moving":false,
            "channel":"","watch":false}}"#
    )
}

fn stop_row_body(row: usize) -> String {
    format!(r#"{{"sender":{row}}}"#)
}

/// A machine configured the way the owner asked for — "configuring
/// multiple test patterns from a generator" — with as many groups as it
/// has rows to put on them.
fn start_app_with_rows(
    device: &ReceiverDevice,
    launcher: Arc<FakeLauncher>,
    rows: &[&str],
) -> Arc<lunalux_bench::app::App> {
    let results = temp_dir("results");
    let mut config = test_config(device.port, &results);
    config.sender.rows = rows.iter().map(|name| name.to_string()).collect();
    lunalux_bench::app::App::new_with_launcher_and_demo_arrival_budget(
        config,
        results.join("config.toml"),
        launcher,
        TEST_ARRIVAL_BUDGET,
    )
}

#[test]
fn a_demo_sends_continuously_gets_patched_and_shows_its_own_counters_then_stops_cleanly() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let app = start_app(&device, Arc::clone(&launcher));
    let page = serve_for_test(&app);

    let started = post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();
    assert_eq!(started["ok"], Value::Bool(true), "{started}");

    let live = expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            let state = sender_state(&page, 0)?;
            (state["phase"] == "live").then_some(state)
        }),
        "the demo never went live",
    );
    assert_eq!(live["channel"], "SDI 1");
    // R-20: the SDP the sender wrote is on the page, not only in a run
    // folder the operator has never heard of.
    let sdp = live["sdp"].as_str().expect("the demo carries its own SDP");
    assert!(sdp.starts_with("v=0"), "{sdp}");
    let resolved = live["resolved"].as_str().expect("no resolved destination");
    assert!(
        resolved.contains("SDI 1"),
        "the confirmation should name what was patched: {resolved}"
    );
    assert!(
        device.state.lock().unwrap().enabled,
        "the box must actually have been patched"
    );

    // The sender's own counters — SenderStatsSnapshot's numbers, read back
    // from lunalux-pattern's --json stdout — must reach the page.
    let with_stats = wait_until(Duration::from_secs(8), || {
        let stats = sender_state(&page, 0)?["stats"].clone();
        stats["frames_sent"]
            .as_u64()
            .filter(|&f| f > 0)
            .map(|_| stats)
    })
    .expect("the sender's counters never showed up");
    assert!(with_stats["frames_sent"].as_u64().unwrap() > 0);

    assert_eq!(
        launcher.spawned.load(Ordering::Relaxed),
        1,
        "one Start must be exactly one spawn"
    );

    // Stop tears down in reverse: the receiver first, then the sender.
    let stopped_ok = post(&page, "/api/v1/demo/stop", "{}").unwrap();
    assert_eq!(stopped_ok["ok"], Value::Bool(true));
    wait_until(Duration::from_secs(8), || {
        (sender_state(&page, 0)?["phase"] == "stopped").then_some(())
    })
    .expect("the demo never reported stopped");
    assert!(
        !device.state.lock().unwrap().enabled,
        "stopping a demo must disconnect the receiver, not just kill the sender"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

/// G-02, from the page: two patterns, two groups, two processes, and each
/// row's Stop touching only its own.
///
/// Only row 0's group (`127.0.0.1`) can be listened to on this machine —
/// 127.0.0.2 is not an assignable address on macOS, so nothing can bind or
/// receive there — which is why row 1 is checked by the command line its
/// generator was actually given. That is the fact that matters anyway: a
/// second `lunalux-pattern` process, aimed somewhere else.
#[test]
fn two_rows_send_two_patterns_to_two_groups_and_stop_independently() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let app = start_app(&device, Arc::clone(&launcher));
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", &start_row_body(0, "bars")).unwrap();
    post(&page, "/api/v1/demo/start", &start_row_body(1, "grid")).unwrap();

    for row in 0..2 {
        expect_phase(
            &page,
            wait_until(Duration::from_secs(20), || {
                (sender_state(&page, row)?["phase"] == "live").then_some(())
            }),
            &format!("sender {} never went live", row + 1),
        );
    }

    // Two generators, on two groups, generating two different pictures.
    assert_eq!(
        launcher.spawned.load(Ordering::Relaxed),
        2,
        "two rows must be two processes"
    );
    let destinations = launcher.destinations();
    assert_eq!(destinations.len(), 2);
    assert_ne!(
        destinations[0], destinations[1],
        "both rows were pointed at the same group: {destinations:?}"
    );
    // Each row got *its own* picture on *its own* group. Paired and
    // sorted rather than compared in spawn order: two rows started a
    // moment apart are two threads racing to reach the launcher, so which
    // one gets there first is not a claim this test has any business
    // making — and under load it is not even stable.
    let groups = app.config().send.groups.clone();
    // `destinations` takes the same lock, so it is read first rather than
    // zipped into a live guard.
    let where_to = launcher.destinations();
    let patterns: Vec<String> = launcher
        .args
        .lock()
        .unwrap()
        .iter()
        .map(|args| args[0].clone())
        .collect();
    let mut started: Vec<(String, String)> = patterns.into_iter().zip(where_to).collect();
    started.sort();
    let mut expected = vec![
        ("bars".to_string(), groups.socket(0).unwrap().to_string()),
        ("grid".to_string(), groups.socket(1).unwrap().to_string()),
    ];
    expected.sort();
    assert_eq!(started, expected);

    // Each row's evidence goes in its own folder, or one sender's SDP
    // would describe the other's stream.
    let demo = get(&page, "/api/v1/demo").unwrap();
    let sdps: Vec<&str> = (0..2)
        .map(|row| {
            demo["senders"][row]["state"]["sdp"]
                .as_str()
                .expect("each row publishes its own transport file")
        })
        .collect();
    assert_ne!(sdps[0], sdps[1], "both rows published the same SDP");

    // Stop one; the other is undisturbed, and its counters go on moving.
    let before = sender_state(&page, 1).unwrap()["stats"]["frames_sent"]
        .as_u64()
        .expect("sender 2 is reporting frames");
    post(&page, "/api/v1/demo/stop", &stop_row_body(0)).unwrap();
    wait_until(Duration::from_secs(8), || {
        (sender_state(&page, 0)?["phase"] == "stopped").then_some(())
    })
    .expect("sender 1 never reported stopped");

    let still_live = expect_phase(
        &page,
        wait_until(Duration::from_secs(8), || {
            let state = sender_state(&page, 1)?;
            let moved = state["stats"]["frames_sent"].as_u64()? > before;
            (moved && state["phase"] == "live").then_some(state)
        }),
        "stopping sender 1 disturbed sender 2",
    );
    assert_eq!(still_live["phase"], "live");
    assert_eq!(
        launcher.spawned.load(Ordering::Relaxed),
        2,
        "stopping one row must not restart anything"
    );

    post(&page, "/api/v1/demo/stop", &stop_row_body(1)).unwrap();
    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

/// A row restarted with different settings must not leave its previous
/// generator alive: two `lunalux-pattern`s on one group interleave their
/// packets into one stream, which is the sending side of R-35's orphan.
#[test]
fn restarting_a_row_reaps_the_generator_it_had() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let app = start_app(&device, Arc::clone(&launcher));
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", &start_row_body(0, "bars")).unwrap();
    expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            (sender_state(&page, 0)?["phase"] == "live").then_some(())
        }),
        "sender 1 never went live",
    );
    let first = Arc::clone(&launcher.processes_alive);
    assert_eq!(first.load(Ordering::Relaxed), 1);

    post(&page, "/api/v1/demo/stop", &stop_row_body(0)).unwrap();
    // The whole point: by the time Stop has answered, the generator is
    // gone — not scheduled to go. Asserted with no waiting at all.
    assert_eq!(
        launcher.processes_alive.load(Ordering::Relaxed),
        0,
        "Stop answered while the generator was still running"
    );

    post(&page, "/api/v1/demo/start", &start_row_body(0, "grid")).unwrap();
    expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            (sender_state(&page, 0)?["phase"] == "live").then_some(())
        }),
        "the restarted sender 1 never went live",
    );
    assert_eq!(
        launcher.processes_alive.load(Ordering::Relaxed),
        1,
        "a restart left more than one generator on this machine"
    );
    assert_eq!(launcher.spawned.load(Ordering::Relaxed), 2);

    post(&page, "/api/v1/demo/stop", &stop_row_body(0)).unwrap();
    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

/// UI-04: Start on a row that is already sending is the page's **Apply** —
/// it restarts the row with the new settings (a raster change is a new
/// route) rather than being refused. What G-02 guarded is unchanged: there
/// is never a second generator on the row's group, before or after.
#[test]
fn starting_a_row_that_is_live_restarts_it_with_one_generator() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let app = start_app(&device, Arc::clone(&launcher));
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();
    expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            (sender_state(&page, 0)?["phase"] == "live").then_some(())
        }),
        "the first demo never went live",
    );

    let again = post(&page, "/api/v1/demo/start", &start_row_body(0, "grid")).unwrap();
    assert!(again["error"].is_null(), "{again}");
    assert!(
        again["message"]
            .as_str()
            .unwrap_or_default()
            .contains("restarted"),
        "{again}"
    );
    expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            let state = sender_state(&page, 0)?;
            (state["phase"] == "live" && state["pattern"].as_str()?.contains("grid")).then_some(())
        }),
        "the restarted row never went live with its new picture",
    );
    assert_eq!(
        launcher.processes_alive.load(Ordering::Relaxed),
        1,
        "an Apply left more than one generator on this row's group"
    );
    assert_eq!(launcher.spawned.load(Ordering::Relaxed), 2);

    // A row this machine does not have is refused by name, rather than
    // silently becoming row 0.
    let nowhere = post(
        &page,
        "/api/v1/demo/start",
        &start_row_body(lunalux_config::DEFAULT_SENDER_ROWS.len(), "bars"),
    )
    .unwrap();
    assert!(
        nowhere["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no sender"),
        "{nowhere}"
    );

    post(&page, "/api/v1/demo/stop", "{}").unwrap();
    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

#[test]
fn a_missing_pattern_binary_is_reported_in_one_sentence_and_nothing_is_patched() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::failing(
        "could not start the pattern sender (target/release/lunalux-pattern): No such file \
         or directory (os error 2)",
    ));
    let app = start_app(&device, launcher);
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();
    let failed = wait_until(Duration::from_secs(8), || {
        let state = sender_state(&page, 0)?;
        (state["phase"] == "failed").then_some(state)
    })
    .expect("the demo never reported failed");
    assert!(failed["message"]
        .as_str()
        .unwrap()
        .contains("pattern sender"));
    assert!(!device.state.lock().unwrap().enabled);

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

#[test]
fn a_sender_nothing_arrives_from_still_publishes_its_sdp_and_keeps_sending() {
    // Rewritten 2026-08-30. This test used to require that a demo whose
    // video never arrived *locally* be failed outright and the box never
    // patched, on the reasoning that a silent sender (M4-11's gap) must not
    // be presented as working.
    //
    // That rule was safe on a one-machine bench and wrong the moment there
    // is a second one. "Nothing arrived here" is the *normal* result of
    // sending anywhere else: multicast loopback is off project-wide, so a
    // stream aimed at another Mac or at a converter over a direct cable
    // never comes back to the sender. Failing the run then killed the
    // sender and, because the SDP was only read afterwards, hid the very
    // file the operator needed to set up the far end — so the two-machine
    // workflow R-20 existed to enable was the one case that could not work.
    //
    // The check is still run and still reported. It is a note now, not a
    // verdict: the SDP is published, the sender keeps sending, and the
    // operator is told plainly that this machine could not see it.
    let device = ReceiverDevice::start();
    // Writes the SDP but never puts a packet on the wire.
    let launcher = Arc::new(FakeLauncher::new(false));
    let app = start_app(&device, launcher);
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();

    // The SDP is the point, and it must not wait on the arrival check —
    // this passes while that check is still running, which is the whole
    // ordering fix.
    let early = wait_until(Duration::from_secs(20), || {
        let state = sender_state(&page, 0)?;
        state["sdp"]
            .as_str()
            .is_some_and(|s| s.contains("v=0"))
            .then_some(state)
    })
    .expect("the demo never published an SDP");
    assert_ne!(
        early["phase"], "failed",
        "the SDP must be published before anything can fail: {early}"
    );

    // Then the arrival check gives up (TEST_ARRIVAL_BUDGET, ~5 s) and says
    // so — without failing the run or taking the SDP away again.
    let state = wait_until(Duration::from_secs(25), || {
        let state = sender_state(&page, 0)?;
        let log = state["log"]
            .as_array()?
            .iter()
            .filter_map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        log.to_lowercase()
            .contains("nothing arrived")
            .then_some(state)
    })
    .expect("the operator was never told this machine could not see the stream");

    assert_ne!(
        state["phase"], "failed",
        "not seeing our own multicast is not a failure: {state}"
    );
    assert!(
        state["sdp"].as_str().is_some_and(|s| s.contains("v=0")),
        "the SDP must survive the arrival check: {state}"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

#[test]
fn an_unreachable_box_does_not_take_the_sender_down_with_it() {
    // The TR-04 shape (2026-08-30): two Macs on a Thunderbolt bridge, no
    // converter reachable from the sender. The demo's patch step used to
    // kill the sender when the box could not be reached, which stopped the
    // stream ~6 s in — right as the operator was carrying its SDP to the
    // other machine. Patching is what Demo offers, not what the sender
    // depends on: it must keep sending, say the patch did not happen, and
    // leave the SDP up.
    let launcher = Arc::new(FakeLauncher::new(true));
    // A port with nothing behind it: find_video_receiver will fail fast.
    let results = temp_dir("results-deadbox");
    let app = lunalux_bench::app::App::new_with_launcher_and_demo_arrival_budget(
        test_config(1, &results),
        results.join("config.toml"),
        launcher,
        TEST_ARRIVAL_BUDGET,
    );
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();

    let state = wait_until(Duration::from_secs(20), || {
        let state = sender_state(&page, 0)?;
        (state["phase"] == "live").then_some(state)
    })
    .expect("the demo never reached live despite the box being unreachable");

    assert!(
        state["sdp"].as_str().is_some_and(|s| s.contains("v=0")),
        "the SDP is the whole point when no box can be patched: {state}"
    );
    let log = state["log"]
        .as_array()
        .expect("a log")
        .iter()
        .filter_map(|l| l.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        log.contains("was not patched"),
        "a skipped patch must be said out loud: {log}"
    );
    assert!(
        state["resolved"].is_null(),
        "nothing was resolved on the box, so nothing may claim to be: {state}"
    );

    // And it is still sending: stop it cleanly rather than finding a corpse.
    // (No device to stop — an unreachable box is this test's premise.)
    post(&page, "/api/v1/demo/stop", "{}").unwrap();
    let _ = std::fs::remove_dir_all(app.results().root());
}

#[test]
fn a_sender_that_dies_on_its_own_is_disconnected_rather_than_left_locked_to_a_dead_group() {
    let device = ReceiverDevice::start();
    // Dies comfortably after arrival + the patch's own settle time, so
    // the demo is genuinely Live before this fires.
    let launcher = Arc::new(FakeLauncher::dying_after(Duration::from_secs(3)));
    let app = start_app(&device, launcher);
    let page = serve_for_test(&app);

    post(&page, "/api/v1/demo/start", start_demo_body()).unwrap();
    expect_phase(
        &page,
        wait_until(Duration::from_secs(20), || {
            (sender_state(&page, 0)?["phase"] == "live").then_some(())
        }),
        "the demo never went live",
    );
    assert!(device.state.lock().unwrap().enabled);

    let failed = wait_until(Duration::from_secs(15), || {
        let state = sender_state(&page, 0)?;
        (state["phase"] == "failed").then_some(state)
    })
    .expect("the demo never noticed the sender died");
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("stopped sending on its own"),
        "{failed}"
    );
    // The exact gap this brief exists to close: the box must not still
    // think it is receiving a stream nothing is sending any more.
    assert!(
        !device.state.lock().unwrap().enabled,
        "a sender that died on its own must not leave the box patched to a dead group"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

/// M6-07's second acceptance criterion, in full: *"a controller (ours or
/// third-party) enabling our 'Pattern' sender starts real packets;
/// disabling stops them."*
///
/// Driven the way a third-party controller would drive it — an IS-05 PATCH
/// onto this machine's own connection API, with no page and no Start
/// button anywhere in the test — and checked at the wire, because
/// `master_enable: true` that produced no packets would be exactly the
/// silent lie this project keeps finding in other people's boxes.
#[test]
fn a_controller_enabling_our_pattern_sender_starts_and_stops_real_packets() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let app = start_app(&device, Arc::clone(&launcher));
    // The page, only so this test can read the demo's own phase — the
    // activation below is still driven entirely over IS-05, with no Start
    // button anywhere in it.
    let probe_page = serve_for_test(&app);
    let node_port = serve_node_for_test(&app.node(), || {
        let receiving = Arc::clone(&app);
        let sending = Arc::clone(&app);
        lunalux_bench::node::Actions::receivers(Arc::new(move |change| {
            receiving.apply_receiver_change(change)
        }))
        .with_senders(Arc::new(move |change, by| {
            sending.apply_sender_change_from(change, by)
        }))
    });

    // Found the way a controller finds it: every sender is listed under
    // the connection API *before* anything is sending, which is what makes
    // routing from one of them one gesture rather than two. G-02: there is
    // one per named row, and a controller sees them all.
    let listed = node_get(node_port, "/x-nmos/connection/v1.1/single/senders");
    let listed = listed.as_array().expect("a list of senders");
    assert_eq!(
        listed.len(),
        lunalux_config::DEFAULT_SENDER_ROWS.len(),
        "{listed:?}"
    );
    let ids: Vec<String> = listed
        .iter()
        .map(|id| id.as_str().unwrap().trim_end_matches('/').to_string())
        .collect();

    // Where each says it will send, read from its own transport file
    // before either has ever sent anything — and no two of them the same,
    // or routing them to two boxes would put one stream on both.
    let declared: Vec<(String, u16)> = ids
        .iter()
        .map(|id| {
            let active = node_get(
                node_port,
                &format!("/x-nmos/connection/v1.1/single/senders/{id}/active"),
            );
            assert_eq!(active["master_enable"], Value::Bool(false));
            (
                active["transport_params"][0]["destination_ip"]
                    .as_str()
                    .expect("it says where it will send")
                    .to_string(),
                active["transport_params"][0]["destination_port"]
                    .as_u64()
                    .expect("and on which port") as u16,
            )
        })
        .collect();
    let mut unique = declared.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        declared.len(),
        "two of this machine's senders advertise one destination: {declared:?}"
    );

    // The rest of this is about the first of them, which is the one whose
    // group can actually be listened to on loopback.
    let id = ids[0].clone();
    let (group, port) = declared[0].clone();

    node_patch(
        node_port,
        &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
        r#"{"master_enable":true,"activation":{"mode":"activate_immediate"}}"#,
    );

    // Wait for the *demo's own* arrival check to finish before opening a
    // socket of our own on that port, rather than holding one open across
    // the activation.
    //
    // This ordering is load-bearing on Linux, and it is the whole of
    // LX-03's demo_smoke story. A started demo verifies its own stream by
    // binding `0.0.0.0:port` with SO_REUSEADDR *and* SO_REUSEPORT, which
    // is correct and is what lets the status panel sample the same group
    // while a run is going. Linux, though, requires **every** socket on a
    // port to set SO_REUSEPORT before any of them may share it — so this
    // test's plain `UdpSocket::bind` was enough to make the product's
    // careful socket fail with EADDRINUSE. The demo then reported, quite
    // honestly, "Could not check whether video is arriving", marked itself
    // failed, and the reconcile pass cleared `master_enable` back to false
    // — a red gate whose cause was the test, not the code under test.
    //
    // Darwin let the same pair of binds through, which is why this stood
    // for as long as it did. Giving our socket the reuse flags would not
    // fix it either: on Linux a socket bound to a specific address takes
    // delivery ahead of a wildcard one, so we would bind successfully and
    // then quietly starve the very arrival check we are waiting on.
    // Waiting is the fix, and it costs the test nothing — a live demo is a
    // demo whose packets have already been seen on the wire by a real
    // socket.
    let phase_is_live = wait_until(Duration::from_secs(20), || {
        (sender_state(&probe_page, 0)?["phase"] == "live").then_some(())
    });
    assert!(
        phase_is_live.is_some(),
        "the sender never went live: {:?}",
        sender_state(&probe_page, 0)
    );
    assert_eq!(
        launcher.spawned.load(Ordering::Relaxed),
        1,
        "one activation must be exactly one pattern process"
    );
    // And the node says the same thing as the wire.
    assert_eq!(
        node_get(
            node_port,
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/active")
        )["master_enable"],
        Value::Bool(true)
    );

    // Now our own ears on the wire, independent of anything the demo
    // reports about itself: `master_enable: true` that produced no packets
    // is exactly the silent lie this project keeps finding in other
    // people's boxes, and this test exists to refuse to tell it.
    let listening = UdpSocket::bind(("127.0.0.1", port)).expect("a socket to hear the pattern on");
    listening
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut buf = [0u8; 2048];
    assert!(
        wait_until(Duration::from_secs(20), || listening.recv(&mut buf).ok()).is_some(),
        "enabling the sender over IS-05 put no packets on {group}:{port}"
    );

    // A second controller enabling a *different* sender starts a second
    // generator, pointed somewhere else — G-02's "two patterns, two
    // boxes", driven entirely from IS-05 with no page in it.
    node_patch(
        node_port,
        &format!("/x-nmos/connection/v1.1/single/senders/{}/staged", ids[1]),
        r#"{"master_enable":true,"activation":{"mode":"activate_immediate"}}"#,
    );
    assert!(
        wait_until(Duration::from_secs(20), || {
            (launcher.spawned.load(Ordering::Relaxed) == 2).then_some(())
        })
        .is_some(),
        "enabling the second sender started no second generator"
    );
    let destinations = launcher.destinations();
    assert_ne!(
        destinations[0], destinations[1],
        "both controller-started senders were aimed at one group: {destinations:?}"
    );
    assert_eq!(
        destinations[1],
        format!("{}:{}", declared[1].0, declared[1].1),
        "the second sender did not send where it told the controller it would"
    );
    node_patch(
        node_port,
        &format!("/x-nmos/connection/v1.1/single/senders/{}/staged", ids[1]),
        r#"{"master_enable":false,"activation":{"mode":"activate_immediate"}}"#,
    );

    node_patch(
        node_port,
        &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
        r#"{"master_enable":false,"activation":{"mode":"activate_immediate"}}"#,
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            // Drain whatever was already in flight, then insist on silence
            // for a whole read timeout.
            while listening.recv(&mut buf).is_ok() {}
            listening.recv(&mut buf).is_err().then_some(())
        })
        .is_some(),
        "disabling the sender left packets on the wire"
    );
    assert_eq!(
        node_get(
            node_port,
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/active")
        )["master_enable"],
        Value::Bool(false)
    );

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}

/// One request against this machine's own node, over HTTP, the way
/// anything else on the network would make it.
fn node_request(port: u16, method: &str, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("this machine's node");
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: \
                 application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

fn node_get(port: u16, path: &str) -> Value {
    let body = node_request(port, "GET", path, "");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{path}: {e} in {body}"))
}

fn node_patch(port: u16, path: &str, body: &str) {
    let answered = node_request(port, "PATCH", path, body);
    let parsed: Value =
        serde_json::from_str(&answered).unwrap_or_else(|e| panic!("{path}: {e} in {answered}"));
    assert!(
        parsed.get("error").is_none(),
        "{path} refused the change: {answered}"
    );
}

/// G-04's acceptance, and the owner's ask end to end: a machine whose
/// `[sender] rows` names four patterns offers four of them, under the
/// names the operator chose, to the page and to the network alike — and
/// two of them run at once on their own groups with their own counters,
/// which is G-02's two-senders proof at N > 2.
///
/// Everything here is the fake launcher on loopback and finishes in
/// seconds; the hardware half of this criterion is the owner's to run.
#[test]
fn four_named_rows_are_four_sources_the_page_and_a_controller_both_see() {
    let device = ReceiverDevice::start();
    let launcher = Arc::new(FakeLauncher::new(true));
    let rows = ["Bars", "Slate", "Grid", "Sync test"];
    let app = start_app_with_rows(&device, Arc::clone(&launcher), &rows);
    let page = serve_for_test(&app);
    let node_port = serve_node_for_test(&app.node(), || {
        let receiving = Arc::clone(&app);
        let sending = Arc::clone(&app);
        lunalux_bench::node::Actions::receivers(Arc::new(move |change| {
            receiving.apply_receiver_change(change)
        }))
        .with_senders(Arc::new(move |change, by| {
            sending.apply_sender_change_from(change, by)
        }))
    });

    // --- what this machine's own page shows -------------------------------
    // One card per row, in the operator's order, named what they named
    // them. The page gets the count from the list, not from a constant.
    let demo = get(&page, "/api/v1/demo").unwrap();
    let senders = demo["senders"].as_array().expect("a list of senders");
    assert_eq!(senders.len(), 4, "{senders:?}");
    let names: Vec<&str> = senders
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, rows);

    // Each on its own group, which is what keeps four rows from
    // interleaving their packets into one another's streams.
    let mut destinations: Vec<&str> = senders
        .iter()
        .map(|s| s["destination"].as_str().unwrap())
        .collect();
    let offered = destinations.len();
    destinations.sort_unstable();
    destinations.dedup();
    assert_eq!(destinations.len(), offered, "two rows share a group");

    // --- what the rest of the network sees --------------------------------
    // Four IS-04 senders, labelled with this machine in front (ADR 0024
    // §3) so that a controller showing every machine's sources in one flat
    // list can still tell whose `Bars` is whose.
    let machine = lunalux_bench::node::machine_label(&app.config());
    let listed = node_get(node_port, "/x-nmos/connection/v1.1/single/senders");
    let ids: Vec<String> = listed
        .as_array()
        .expect("a list of senders")
        .iter()
        .map(|id| id.as_str().unwrap().trim_end_matches('/').to_string())
        .collect();
    assert_eq!(ids.len(), 4, "{listed:?}");

    let advertised = node_get(node_port, "/x-nmos/node/v1.3/senders");
    let labels: Vec<&str> = advertised
        .as_array()
        .expect("a list of senders")
        .iter()
        .map(|sender| sender["label"].as_str().unwrap())
        .collect();
    for name in rows {
        let expected = format!("{machine} · {name}");
        assert!(
            labels.contains(&expected.as_str()),
            "{expected} is not advertised: {labels:?}"
        );
    }

    // --- two of them at once, which is the proof G-02 left at two ---------
    // Deliberately not rows 0 and 1: a machine that only ever worked for
    // the first two rows would pass that.
    post(&page, "/api/v1/demo/start", &start_row_body(2, "grid")).unwrap();
    post(&page, "/api/v1/demo/start", &start_row_body(3, "bars")).unwrap();
    for row in [2, 3] {
        expect_phase(
            &page,
            wait_until(Duration::from_secs(20), || {
                (sender_state(&page, row)?["phase"] == "live").then_some(())
            }),
            &format!("row {} never went live", row + 1),
        );
    }
    assert_eq!(
        launcher.spawned.load(Ordering::Relaxed),
        2,
        "two rows must be two processes, and the other two must not have started"
    );
    let running = launcher.destinations();
    assert_ne!(
        running[0], running[1],
        "both rows were pointed at one group: {running:?}"
    );

    // Per-row stats, and per-row transport files: one row's evidence must
    // never describe another row's stream.
    let demo = get(&page, "/api/v1/demo").unwrap();
    let sdps: Vec<&str> = [2, 3]
        .iter()
        .map(|&row| {
            demo["senders"][row]["state"]["sdp"]
                .as_str()
                .expect("each row publishes its own transport file")
        })
        .collect();
    assert_ne!(sdps[0], sdps[1], "both rows published the same SDP");
    for row in [2, 3] {
        assert!(
            sender_state(&page, row).unwrap()["stats"]["frames_sent"]
                .as_u64()
                .is_some(),
            "row {} reports no frames of its own",
            row + 1
        );
    }
    // The rows nobody started are still offered, and still empty — a row
    // is a standing source whether or not anything is in it.
    for row in [0, 1] {
        assert!(
            sender_state(&page, row).unwrap().is_null(),
            "row {} started itself",
            row + 1
        );
    }

    // --- four independent start/stops -------------------------------------
    let before = sender_state(&page, 3).unwrap()["stats"]["frames_sent"]
        .as_u64()
        .expect("row 4 is reporting frames");
    post(&page, "/api/v1/demo/stop", &stop_row_body(2)).unwrap();
    wait_until(Duration::from_secs(8), || {
        (sender_state(&page, 2)?["phase"] == "stopped").then_some(())
    })
    .expect("row 3 never reported stopped");
    expect_phase(
        &page,
        wait_until(Duration::from_secs(8), || {
            let state = sender_state(&page, 3)?;
            (state["stats"]["frames_sent"].as_u64()? > before && state["phase"] == "live")
                .then_some(state)
        }),
        "stopping row 3 disturbed row 4",
    );
    post(&page, "/api/v1/demo/stop", &stop_row_body(3)).unwrap();

    // And a row this machine does not have is refused by name rather than
    // silently becoming row 0.
    let nowhere = post(&page, "/api/v1/demo/start", &start_row_body(4, "bars")).unwrap();
    assert!(
        nowhere["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no sender"),
        "{nowhere}"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(app.results().root());
}
