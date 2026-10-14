//! Watch and the visual check, with no GPU and no window — the plumbing
//! `run.rs` and `watch.rs` share with a real `viewer-dev`, driven through a
//! fake [`lunalux_bench::launcher::ProcessLauncher`] instead.
//!
//! This is the "headless CI coverage" M4-04 asks for: the spawn/reap/
//! snapshot lifecycle proven end to end — over the same HTTP API the page
//! uses — without a wgpu adapter or a display, which CI has neither of.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use st2110_core::{rtp, srd};

use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

mod support;
use support::{free_port, serve_for_test, wait_until};

/// Stands in for a real PNG: small, ASCII, and enough to prove the bytes
/// that were written are the bytes that come back over `/api/v1/history/snapshot`.
const FAKE_SNAPSHOT: &[u8] = b"not a real png -- just a marker for the test";

/// A launcher that never touches a process or a GPU: it records every spawn
/// and, when asked, drops a fake snapshot where `viewer-dev --snapshot`
/// would have written a real one.
struct FakeLauncher {
    spawned: Arc<AtomicUsize>,
    /// The SDP set handed to each spawn, in order — so a test can assert
    /// that three channels went to *one* process as three `--sdp` flags
    /// rather than to three processes (M4-14).
    sdp_paths: Arc<Mutex<Vec<Vec<PathBuf>>>>,
    writes_snapshot: bool,
    fails: bool,
}

struct FakeProcess {
    killed: bool,
}

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        if self.killed {
            ProcessState::Exited { code: Some(0) }
        } else {
            ProcessState::Running
        }
    }
    fn kill(&mut self) {
        self.killed = true;
    }
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        assert_eq!(
            binary,
            Binary::Viewer,
            "this fake only stands in for the viewer"
        );
        if self.fails {
            return Err("no wgpu adapter on this fake".to_string());
        }
        self.spawned.fetch_add(1, Ordering::Relaxed);
        self.sdp_paths
            .lock()
            .unwrap()
            .push(arg_values(args, "--sdp"));
        if self.writes_snapshot {
            let snapshot = arg_value(args, "--snapshot").expect("no --snapshot in the args");
            let _ = std::fs::write(snapshot, FAKE_SNAPSHOT);
        }
        Ok(Box::new(FakeProcess { killed: false }))
    }
}

/// The value following `flag` in an argument list — how a fake launcher
/// reads back what it was actually told, the same shape a real one's
/// `Command` would have received.
fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// Every value that follows one of several occurrences of `flag` — how a
/// fake launcher reads back a repeated flag like `--sdp`.
fn arg_values(args: &[String], flag: &str) -> Vec<PathBuf> {
    args.iter()
        .zip(args.iter().skip(1))
        .filter(|(a, _)| *a == flag)
        .map(|(_, value)| PathBuf::from(value))
        .collect()
}

#[test]
fn a_standalone_watch_goes_live_writes_a_snapshot_and_stops_cleanly() {
    let device = SenderOnlyDevice::start();
    let results = temp_dir("watch-lifecycle");
    let spawned = Arc::new(AtomicUsize::new(0));
    let sdp_paths = Arc::new(Mutex::new(Vec::new()));
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::clone(&spawned),
        sdp_paths: Arc::clone(&sdp_paths),
        writes_snapshot: true,
        fails: false,
    });

    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );
    let page = serve_for_test(&app);

    // Not being watched yet: stopping it is a refusal, not a silent no-op.
    let stopped_early = post(&page, "/api/v1/watch/stop", r#"{"channel":"SDI 1"}"#).unwrap();
    assert!(stopped_early["error"]
        .as_str()
        .unwrap()
        .contains("not being watched"));

    let started = post(&page, "/api/v1/watch/start", r#"{"channel":"SDI 1"}"#).unwrap();
    assert_eq!(started["ok"], Value::Bool(true));

    // Starting it again while it is live is refused too — one viewer at a
    // time per sender (M4-04).
    let again = post(&page, "/api/v1/watch/start", r#"{"channel":"SDI 1"}"#).unwrap();
    assert!(again["error"]
        .as_str()
        .unwrap()
        .contains("Already watching"));

    let live = wait_until(Duration::from_secs(5), || {
        let watch = get(&page, "/api/v1/watch")?;
        let channel = watch["channels"][0].clone();
        (channel["phase"] == "live").then_some(channel)
    })
    .expect("the watch never went live");
    assert_eq!(live["channel"], "SDI 1");

    assert_eq!(
        spawned.load(Ordering::Relaxed),
        1,
        "the viewer was spawned exactly once"
    );
    let spawn_args = sdp_paths.lock().unwrap()[0].clone();
    assert_eq!(spawn_args.len(), 1, "one channel is one --sdp");
    let sdp_text = std::fs::read_to_string(&spawn_args[0]).unwrap();
    assert!(
        sdp_text.contains("m=video"),
        "the SDP handed to the viewer has no video in it"
    );

    post(&page, "/api/v1/watch/stop", r#"{"channel":"SDI 1"}"#).unwrap();
    let stopped = wait_until(Duration::from_secs(5), || {
        let watch = get(&page, "/api/v1/watch")?;
        let channel = watch["channels"][0].clone();
        channel["finished"]
            .as_bool()
            .unwrap_or(false)
            .then_some(channel)
    })
    .expect("the watch never finished");
    assert_eq!(stopped["phase"], "stopped");
    let snapshot_url = stopped["snapshot_url"].as_str().expect("no snapshot url");

    let bytes = get_bytes(&page, snapshot_url);
    assert_eq!(
        bytes, FAKE_SNAPSHOT,
        "the browser did not get the bytes the viewer wrote"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

#[test]
fn a_live_watch_pauses_the_status_pollers_arrival_sample_and_a_stopped_one_resumes_it() {
    // The M4-16 regression, over the same App a real session runs on: the
    // status poller's arrival sample must stand down for the whole of a
    // Watch's lifetime, not just a Run's. `App::refresh_status`'s guard
    // (`App::measuring`, before this fix) already worked for a Run; Watch
    // simply never registered with it, so this same assertion made against
    // watch.rs before M4-16 fails — and a future receiving feature that
    // repeats that mistake fails it the same way.
    let device = SenderOnlyDevice::start();
    let results = temp_dir("watch-pauses-arrival-sample");
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::new(AtomicUsize::new(0)),
        sdp_paths: Arc::new(Mutex::new(Vec::new())),
        writes_snapshot: false,
        fails: false,
    });
    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );

    app.refresh_status();
    assert!(
        !app.status().arrival_paused,
        "nothing is receiving yet — the panel should be sampling the wire"
    );

    app.start_watch("SDI 1").unwrap();
    wait_until(Duration::from_secs(5), || {
        app.watch_states()
            .into_iter()
            .find(|s| s.phase.as_str() == "live")
    })
    .expect("the watch never went live");

    app.refresh_status();
    assert!(
        app.status().arrival_paused,
        "a live watch must pause the status poller's own arrival sample"
    );

    app.stop_watch("SDI 1").unwrap();
    wait_until(Duration::from_secs(5), || {
        app.watch_states()
            .into_iter()
            .find(|s| s.phase.is_finished())
    })
    .expect("the watch never stopped");

    app.refresh_status();
    assert!(
        !app.status().arrival_paused,
        "nothing is receiving any more — the panel should resume sampling"
    );

    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

#[test]
fn watching_three_channels_opens_one_window_with_three_streams_in_it() {
    // M4-14's whole point, over the same HTTP API the page uses: pressing
    // Watch on three channels must leave *one* viewer process running with
    // three `--sdp` flags. Three processes would be three BPF taps, which
    // is the arrangement that damaged 85% of frames on the bench.
    let device = SenderOnlyDevice::start();
    let results = temp_dir("watch-three-channels");
    let spawned = Arc::new(AtomicUsize::new(0));
    let sdp_paths = Arc::new(Mutex::new(Vec::new()));
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::clone(&spawned),
        sdp_paths: Arc::clone(&sdp_paths),
        writes_snapshot: true,
        fails: false,
    });
    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );
    let page = serve_for_test(&app);

    for channel in ["SDI 1", "SDI 2", "SDI 3"] {
        post(
            &page,
            "/api/v1/watch/start",
            &format!(r#"{{"channel":"{channel}"}}"#),
        )
        .unwrap();
        // Wait for the set to actually be live before adding to it, so the
        // test measures the steady state rather than a race.
        wait_until(Duration::from_secs(5), || {
            let watch = get(&page, "/api/v1/watch")?;
            let channels = watch["channels"].as_array()?.clone();
            channels
                .iter()
                .all(|row| row["phase"] == "live")
                .then_some(channels)
        })
        .unwrap_or_else(|| panic!("the watch never went live after adding {channel}"));
    }

    let watch = get(&page, "/api/v1/watch").unwrap();
    let rows = watch["channels"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "one row per channel: {rows:?}");
    let mut named: Vec<&str> = rows
        .iter()
        .map(|row| row["channel"].as_str().unwrap())
        .collect();
    named.sort_unstable();
    assert_eq!(named, ["SDI 1", "SDI 2", "SDI 3"]);

    // The last spawn is the live one, and it carries every channel.
    let spawns = sdp_paths.lock().unwrap().clone();
    let live = spawns.last().expect("nothing was ever spawned");
    assert_eq!(
        live.len(),
        3,
        "three channels must be three --sdp flags on one process, got {live:?}"
    );
    for path in live {
        let sdp = std::fs::read_to_string(path).unwrap();
        assert!(sdp.contains("m=video"), "{path:?} is not an SDP");
    }
    // Three different streams, not the same one three times.
    let mut groups: Vec<String> = live
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .filter_map(|sdp| {
            sdp.lines()
                .find(|line| line.starts_with("c=IN IP4"))
                .map(str::to_string)
        })
        .collect();
    groups.sort();
    groups.dedup();
    assert_eq!(groups.len(), 3, "the three streams are not distinct");

    // Stopping one leaves the other two showing, in a new single window.
    post(&page, "/api/v1/watch/stop", r#"{"channel":"SDI 2"}"#).unwrap();
    let remaining = wait_until(Duration::from_secs(5), || {
        let watch = get(&page, "/api/v1/watch")?;
        let rows = watch["channels"].as_array()?.clone();
        let live: Vec<&Value> = rows.iter().filter(|row| row["phase"] == "live").collect();
        (live.len() == 2).then(|| {
            let mut names: Vec<String> = live
                .iter()
                .map(|row| row["channel"].as_str().unwrap().to_string())
                .collect();
            names.sort();
            names
        })
    })
    .expect("the remaining two channels never settled");
    assert_eq!(remaining, ["SDI 1", "SDI 3"]);
    let spawns = sdp_paths.lock().unwrap().clone();
    assert_eq!(
        spawns.last().unwrap().len(),
        2,
        "after stopping one, the window shows the other two"
    );
    // And SDI 2's row is still there, finished, so its evidence stays
    // reachable rather than vanishing with the window.
    let watch = get(&page, "/api/v1/watch").unwrap();
    let stopped = watch["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["channel"] == "SDI 2")
        .expect("SDI 2's row disappeared when it stopped");
    assert_eq!(stopped["finished"], Value::Bool(true));

    post(&page, "/api/v1/watch/stop", r#"{"channel":"SDI 1"}"#).unwrap();
    post(&page, "/api/v1/watch/stop", r#"{"channel":"SDI 3"}"#).unwrap();
    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

#[test]
fn watching_a_channel_that_does_not_exist_says_so_in_one_sentence() {
    let device = SenderOnlyDevice::start();
    let results = temp_dir("watch-no-such-channel");
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::new(AtomicUsize::new(0)),
        sdp_paths: Arc::new(Mutex::new(Vec::new())),
        writes_snapshot: false,
        fails: false,
    });
    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );

    app.start_watch("SDI 9").unwrap();
    let failed = wait_until(Duration::from_secs(5), || {
        let states = app.watch_states();
        states.first().cloned().filter(|s| s.phase.is_finished())
    })
    .expect("the watch never finished");
    assert_eq!(failed.phase.as_str(), "failed");
    assert!(!failed.message.is_empty());
    // Failure honesty (M2-08 house style, M4-04 reuses it): a sentence a
    // person can act on, never a bare protocol name.
    assert!(!failed.message.contains("NoSuchSender"));
    assert!(failed.advice.is_some());

    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

#[test]
#[ignore = "asserts a whole-run packet-loss verdict of 'clean' (<1% loss) \
            from a real, paced loopback measurement; a scheduler hiccup on \
            a loaded or virtualized CI host can push transient loss over \
            that threshold even with fully correct receive code"]
fn a_viewer_that_fails_to_open_does_not_fail_the_run() {
    let device = LoopbackDevice::start();
    let results = temp_dir("watch-viewer-fails");
    let sending = Arc::new(AtomicBool::new(true));
    let sender = spawn_sender(device.stream_port, Arc::clone(&sending));
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::new(AtomicUsize::new(0)),
        sdp_paths: Arc::new(Mutex::new(Vec::new())),
        writes_snapshot: false,
        fails: true,
    });
    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );
    let page = serve_for_test(&app);

    let started = post(
        &page,
        "/api/v1/run/start",
        r#"{"test":"visual-check","channel":"SDI 1","seconds":3}"#,
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true));

    let run = wait_until(Duration::from_secs(30), || {
        let run = get(&page, "/api/v1/run")?;
        run["finished"].as_bool().unwrap_or(false).then_some(run)
    })
    .expect("the run never finished");

    // The window could not open, but the loss measurement — the thing the
    // operator actually asked "does this look right" alongside — still
    // ran and answered honestly.
    assert_eq!(run["phase"], "done", "{}", run["message"]);
    assert_eq!(run["verdict"]["outcome"], "clean");
    assert!(
        run["log"].as_array().unwrap().iter().any(|line| line
            .as_str()
            .unwrap_or("")
            .contains("Could not open a viewer window")),
        "no explanation logged for the missing window: {:?}",
        run["log"]
    );
    assert_eq!(
        run["snapshot_url"],
        Value::Null,
        "no viewer ran, so there is nothing to show"
    );

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

#[test]
#[ignore = "asserts a whole-run packet-loss verdict of 'clean' (<1% loss) \
            from a real, paced loopback measurement; a scheduler hiccup on \
            a loaded or virtualized CI host can push transient loss over \
            that threshold even with fully correct receive code"]
fn a_visual_check_opens_a_viewer_and_the_snapshot_lands_in_the_run_and_history() {
    let device = LoopbackDevice::start();
    let results = temp_dir("watch-visual-check");
    let sending = Arc::new(AtomicBool::new(true));
    let sender = spawn_sender(device.stream_port, Arc::clone(&sending));
    let spawned = Arc::new(AtomicUsize::new(0));
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::clone(&spawned),
        sdp_paths: Arc::new(Mutex::new(Vec::new())),
        writes_snapshot: true,
        fails: false,
    });
    let app = lunalux_bench::app::App::new_with_launcher(
        test_config(device.port, &results),
        results.join("config.toml"),
        launcher,
    );
    let page = serve_for_test(&app);

    // "watch": false in the request — the visual check opens one anyway,
    // because its policy is Always, not Optional.
    let started = post(
        &page,
        "/api/v1/run/start",
        r#"{"test":"visual-check","channel":"SDI 1","seconds":3,"watch":false}"#,
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true));

    let run = wait_until(Duration::from_secs(30), || {
        let run = get(&page, "/api/v1/run")?;
        run["finished"].as_bool().unwrap_or(false).then_some(run)
    })
    .expect("the run never finished");
    assert_eq!(run["phase"], "done", "{}", run["message"]);
    assert_eq!(
        spawned.load(Ordering::Relaxed),
        1,
        "a visual check must always open a viewer"
    );

    let run_snapshot_url = run["snapshot_url"]
        .as_str()
        .expect("no snapshot on the run view");
    assert_eq!(get_bytes(&page, run_snapshot_url), FAKE_SNAPSHOT);

    // And it is what "the result page" and its history both mean, per the
    // brief: the same picture shows up looking the run up later.
    let history = get(&page, "/api/v1/history?limit=5").unwrap();
    let entry = &history["runs"][0];
    assert_eq!(entry["test_name"], "Visual check");
    assert_eq!(
        entry["snapshot_url"].as_str().unwrap(),
        run_snapshot_url,
        "the run view and the history must point at the same evidence"
    );

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

// ---------------------------------------------------------------------
// Fixtures — deliberately small, separate stubs rather than reusing
// `tests/smoke.rs`'s: a standalone watch never touches `active`/`staged`
// at all, so a device that only answers `/senders` and `/transportfile`
// is the honest minimum for the tests that do not need real packet flow.
// ---------------------------------------------------------------------

const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const ROW_BYTES: usize = (WIDTH as usize) * 5 / 2;
const PAYLOAD_TYPE: u8 = 96;

/// Answers IS-04's sender list and IS-05's transport file only — enough
/// for `find_video_sender` and `transport_file`, which is all a standalone
/// watch ever calls.
struct SenderOnlyDevice {
    port: u16,
    listener: Arc<TcpListener>,
    running: Arc<AtomicBool>,
}

impl SenderOnlyDevice {
    fn start() -> Self {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let port = listener.local_addr().unwrap().port();
        let running = Arc::new(AtomicBool::new(true));
        let thread_listener = Arc::clone(&listener);
        let thread_running = Arc::clone(&running);
        std::thread::spawn(move || {
            for stream in thread_listener.incoming() {
                if !thread_running.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (kind, body) = sender_only_answer(&path);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self {
            port,
            listener,
            running,
        }
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.listener.local_addr().unwrap());
    }
}

/// Three senders, so a watch on a *set* of channels has a set to watch.
/// Their ids differ only in the last digit, which is what
/// [`sender_only_answer`] keys the transport file off.
const SENDERS: [(&str, &str, u16); 3] = [
    ("11111111-2222-3333-4444-555555555551", "SDI 1", 5004),
    ("11111111-2222-3333-4444-555555555552", "SDI 2", 5005),
    ("11111111-2222-3333-4444-555555555553", "SDI 3", 5006),
];

fn sender_only_answer(path: &str) -> (&'static str, String) {
    if path.ends_with("/senders") {
        let list: Vec<String> = SENDERS
            .iter()
            .map(|(id, name, _)| {
                format!(r#"{{"id":"{id}","description":"{name}","label":"{name}"}}"#)
            })
            .collect();
        return ("application/json", format!("[{}]", list.join(",")));
    }
    if path.ends_with("/transportfile") {
        // Which sender's file, by the id in the path — a watch on three
        // channels must get three *different* streams, or the test would
        // pass on a bug that handed the same SDP to all of them.
        let (_, name, port) = SENDERS
            .iter()
            .find(|(id, _, _)| path.contains(id))
            .copied()
            .unwrap_or(SENDERS[0]);
        // 5004 -> 239.10.10.1, 5005 -> .2, 5006 -> .3
        let group = port - 5003;
        return (
            "application/sdp",
            format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns={name}\r\nt=0 0\r\n\
                 m=video {port} RTP/AVP 96\r\nc=IN IP4 239.10.10.{group}\r\n\
                 a=rtpmap:96 raw/90000\r\n\
                 a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=320; height=64; \
                 exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
                 TP=2110TPN;\r\na=mediaclk:direct=0\r\n"
            ),
        );
    }
    ("application/json", "{}".to_string())
}

/// The full stub `tests/smoke.rs` uses — one video sender, always
/// transmitting, describing a real loopback stream — for the tests that
/// need an actual measurement to run alongside the (fake) viewer.
struct LoopbackDevice {
    port: u16,
    stream_port: u16,
    listener: Arc<TcpListener>,
    running: Arc<AtomicBool>,
}

impl LoopbackDevice {
    fn start() -> Self {
        let stream_port = free_port();
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let port = listener.local_addr().unwrap().port();
        let running = Arc::new(AtomicBool::new(true));
        let thread_listener = Arc::clone(&listener);
        let thread_running = Arc::clone(&running);
        std::thread::spawn(move || {
            for stream in thread_listener.incoming() {
                if !thread_running.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 2048];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (kind, body) = loopback_answer(&path, stream_port);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self {
            port,
            stream_port,
            listener,
            running,
        }
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.listener.local_addr().unwrap());
    }
}

fn loopback_answer(path: &str, stream_port: u16) -> (&'static str, String) {
    const SENDER: &str = "11111111-2222-3333-4444-555555555555";
    if path.ends_with("/senders") {
        return (
            "application/json",
            format!(r#"[{{"id":"{SENDER}","description":"SDI 1","label":"SDI 1"}}]"#),
        );
    }
    if path.ends_with("/active") || path.ends_with("/staged") {
        return (
            "application/json",
            format!(
                r#"{{"master_enable":true,"transport_params":[
                    {{"destination_ip":"127.0.0.1","destination_port":{stream_port}}}]}}"#
            ),
        );
    }
    if path.ends_with("/transportfile") {
        return (
            "application/sdp",
            format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=SDI 1\r\nt=0 0\r\n\
                 m=video {stream_port} RTP/AVP {PAYLOAD_TYPE}\r\nc=IN IP4 127.0.0.1\r\n\
                 a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
                 a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
                 height={HEIGHT}; exactframerate=60; colorimetry=BT709; PM=2110GPM; \
                 SSN=ST2110-20:2017; TP=2110TPN;\r\n\
                 a=mediaclk:direct=0\r\n"
            ),
        );
    }
    ("application/json", "{}".to_string())
}

/// Sends a real 2110-20 stream to loopback until told to stop — identical
/// in shape to `tests/smoke.rs`'s, kept local so this file does not depend
/// on that one's internals.
fn spawn_sender(port: u16, sending: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a sending socket");
        let row = vec![0x55u8; ROW_BYTES];
        let mut packet = [0u8; 2048];
        let mut sequence: u32 = 0;
        let mut timestamp: u32 = 0;
        let frame_time = Duration::from_micros(16_667);

        while sending.load(Ordering::Relaxed) {
            let frame_started = Instant::now();
            for line in 0..HEIGHT as u16 {
                let mut payload = [0u8; 2048];
                let payload_len = srd::build_into(
                    &mut payload,
                    (sequence >> 16) as u16,
                    &[srd::SrdSegment {
                        row_number: line,
                        field: false,
                        pixel_offset: 0,
                        data: &row,
                    }],
                )
                .expect("a payload that fits");
                let header = rtp::RtpHeader {
                    marker: line == HEIGHT as u16 - 1,
                    payload_type: PAYLOAD_TYPE,
                    sequence_number: sequence as u16,
                    timestamp,
                    ssrc: 0x2110_2110,
                    csrc: [0; 15],
                    csrc_count: 0,
                    extension: None,
                    padding_len: None,
                };
                let len = rtp::build_into(&mut packet, &header, None, &payload[..payload_len])
                    .expect("a packet that fits");
                let _ = socket.send_to(&packet[..len], ("127.0.0.1", port));
                sequence = sequence.wrapping_add(1);
            }
            timestamp = timestamp.wrapping_add(1500);
            if let Some(rest) = frame_time.checked_sub(frame_started.elapsed()) {
                std::thread::sleep(rest);
            }
        }
    })
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-watch-smoke-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

/// Fetches raw bytes (the snapshot route, not JSON), by finding the header
/// boundary in the response and keeping the bytes exactly as sent.
fn get_bytes(base: &str, path: &str) -> Vec<u8> {
    let addr = base.trim_start_matches("http://");
    // A link the server hands the page is relative (N-12: the page may be
    // served under `/machines/<key>/`); a browser resolves it against the
    // page, which here is at the root.
    let path = &if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).unwrap();
    let boundary = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header/body boundary in the response");
    answer[boundary + 4..].to_vec()
}

/// The settings this test runs on, built here rather than read from the
/// machine.
///
/// `lunalux-config`'s crate docs make this the rule for the whole project:
/// no test may depend on a developer's own `config.toml`, so `App` is
/// always handed an explicit configuration and the settings *file* it
/// would save to points inside this test's own temporary directory.
fn test_config(device_port: u16, results: &std::path::Path) -> lunalux_config::Config {
    let mut config = lunalux_config::Config::default();
    config.device.address = "127.0.0.1".into();
    config.device.port = device_port;
    // Loopback: the stream is unicast to 127.0.0.1, so this is the
    // interface it arrives on.
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.to_path_buf();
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

#[test]
fn pasted_sdp_is_watched_with_no_device_anywhere_in_the_chain() {
    // TR-04 (2026-08-30): the receiving Mac of a two-machine test has no
    // converter. Pasting the sender's SDP and pressing "Watch on this machine"
    // must open a viewer without one NMOS request being made — the failure
    // this pins was "cannot reach the video device at :8090" on a machine
    // whose device address was, correctly, empty.
    let results = temp_dir("watch-pasted");
    let spawned = Arc::new(AtomicUsize::new(0));
    let sdp_paths = Arc::new(Mutex::new(Vec::new()));
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::clone(&spawned),
        sdp_paths: Arc::clone(&sdp_paths),
        writes_snapshot: true,
        fails: false,
    });

    // No device: empty address, the fresh-install shape.
    let mut config = lunalux_config::Config::default();
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.to_path_buf();
    let app =
        lunalux_bench::app::App::new_with_launcher(config, results.join("config.toml"), launcher);
    let page = serve_for_test(&app);

    let sdp = "v=0\r\no=- 1 1 IN IP4 10.99.0.1\r\ns=TB bridge pattern\r\nt=0 0\r\n\
               m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.10.10.1/64\r\n\
               a=rtpmap:96 raw/90000\r\n\
               a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
               exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
               TP=2110TPN;\r\na=mediaclk:direct=0\r\n";
    let started = post(
        &page,
        "/api/v1/watch/start",
        &serde_json::json!({ "sdp": sdp }).to_string(),
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true), "{started}");

    // The row appears under the SDP's own session name, goes live, and the
    // viewer was really spawned with an --sdp path whose file holds the
    // pasted text.
    let live = wait_until(Duration::from_secs(5), || {
        let watch = get(&page, "/api/v1/watch")?;
        let row = watch["channels"]
            .as_array()?
            .iter()
            .find(|w| w["channel"] == "TB bridge pattern")?
            .clone();
        (row["phase"] == "live").then_some(row)
    })
    .expect("the pasted stream never went live");
    assert_eq!(live["phase"], "live", "{live}");
    assert_eq!(spawned.load(Ordering::Relaxed), 1, "one viewer window");
    let paths = sdp_paths.lock().unwrap().clone();
    let written = std::fs::read_to_string(&paths[0][0]).expect("the SDP file the viewer was given");
    assert!(
        written.contains("239.10.10.1"),
        "the viewer must be pointed at the pasted stream: {written}"
    );

    // And garbage is refused with a sentence, not a dead window.
    let refused = post(
        &page,
        "/api/v1/watch/start",
        &serde_json::json!({ "sdp": "this is not an sdp" }).to_string(),
    )
    .unwrap();
    assert!(
        refused["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{refused}"
    );

    post(
        &page,
        "/api/v1/watch/stop",
        r#"{"channel":"TB bridge pattern"}"#,
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&results);
}

/// N-14: a Watch window's own report makes its Utilization row measured,
/// the same as an application's receiver report does — before any report
/// has arrived the row is still the SDP-format estimate TOOL-06 always gave
/// it.
#[test]
fn a_watch_windows_report_makes_its_utilization_row_measured() {
    let results = temp_dir("watch-reports");
    let launcher = Arc::new(FakeLauncher {
        spawned: Arc::new(AtomicUsize::new(0)),
        sdp_paths: Arc::new(Mutex::new(Vec::new())),
        writes_snapshot: false,
        fails: false,
    });

    let mut config = lunalux_config::Config::default();
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.to_path_buf();
    let app =
        lunalux_bench::app::App::new_with_launcher(config, results.join("config.toml"), launcher);
    let page = serve_for_test(&app);

    let sdp = "v=0\r\no=- 1 1 IN IP4 10.99.0.1\r\ns=TB bridge pattern\r\nt=0 0\r\n\
               m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.10.10.1/64\r\n\
               a=rtpmap:96 raw/90000\r\n\
               a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
               exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
               TP=2110TPN;\r\na=mediaclk:direct=0\r\n";
    let started = post(
        &page,
        "/api/v1/watch/start",
        &serde_json::json!({ "sdp": sdp }).to_string(),
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true), "{started}");
    wait_until(Duration::from_secs(5), || {
        let watch = get(&page, "/api/v1/watch")?;
        let row = watch["channels"]
            .as_array()?
            .iter()
            .find(|w| w["channel"] == "TB bridge pattern")?
            .clone();
        (row["phase"] == "live").then_some(())
    })
    .expect("the pasted stream never went live");

    lunalux_bench::utilization::spawn(Arc::clone(&app));
    let session = |document: &Value| {
        document["lunalux"]["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["label"] == "TB bridge pattern")
            .cloned()
    };
    let estimated = wait_until(Duration::from_secs(10), || {
        session(&get(&page, "/api/v1/utilization")?)
    })
    .expect("the pasted stream's row never appeared");
    assert_eq!(
        estimated["estimated"],
        Value::Bool(true),
        "no report yet, so this is still the SDP's own estimate: {estimated}"
    );
    assert!(estimated["report"].is_null(), "{estimated}");

    let reported = post(
        &page,
        "/api/v1/watch/report",
        &serde_json::json!({
            "reports": [{
                "key": "TB bridge pattern",
                "counters": {
                    "payload_bytes": 4_000_000u64,
                    "packets": 2_800u64,
                    "frames": 60u64,
                    "packets_lost": 0u64,
                    "frames_damaged": 0u64,
                },
            }],
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(reported, serde_json::json!({}));

    let measured = wait_until(Duration::from_secs(10), || {
        session(&get(&page, "/api/v1/utilization")?)
            .filter(|s| s["estimated"] == Value::Bool(false))
    })
    .expect("the row never turned measured after a report arrived");
    assert!(measured["report"].is_object(), "{measured}");
    assert_eq!(measured["report"]["packets_lost"], 0);

    // A key nothing here is watching is filed nowhere — a stray or stale
    // report can never be mistaken for one of this window's own channels.
    let ignored = post(
        &page,
        "/api/v1/watch/report",
        &serde_json::json!({
            "reports": [{ "key": "not a channel anyone opened", "counters": null }],
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(ignored, serde_json::json!({}));

    post(
        &page,
        "/api/v1/watch/stop",
        r#"{"channel":"TB bridge pattern"}"#,
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&results);
}
