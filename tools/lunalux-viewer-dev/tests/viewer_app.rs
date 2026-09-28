//! V-06: LunaLux Viewer is an application — driven through its own API, as
//! a studio automation system (or its settings page) drives it.
//!
//! The real binary, a scratch settings folder, no network (`--no-nmos`:
//! the node side is `lunalux-bench`'s `tests/viewer_app.rs` and the
//! drive in this brief's SESSION-NOTES). Real windows open, as in
//! `shutdown.rs`; a machine with no display or GPU skips, as that one
//! does.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn viewer_bin() -> &'static str {
    env!("CARGO_BIN_EXE_viewer-dev")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-v06-app-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A Viewer this test started. Killed if the test fails before quitting
/// it, so a failed assertion never leaves a window on somebody's screen.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// A running Viewer and the port its page is on — or `None` when this
/// machine cannot open a window at all, which is a skip, not a failure.
fn launch(config: &Path) -> Option<(Running, u16)> {
    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", config)
        .args(["--no-nmos", "--page-port", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer-dev");
    let stderr = child.stderr.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let until = Instant::now() + Duration::from_secs(15);
    let mut said = Vec::new();
    while Instant::now() < until {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            if let Some(port) = line
                .split("settings at http://127.0.0.1:")
                .nth(1)
                .and_then(|rest| rest.trim_end_matches('/').parse().ok())
            {
                // Keep draining, so the pipe never fills.
                std::thread::spawn(move || for _ in rx {});
                return Some((Running(child), port));
            }
            said.push(line);
        }
        if let Ok(Some(status)) = child.try_wait() {
            eprintln!(
                "SKIPPED: viewer-dev exited ({status}) before its page was up — no display here? {said:?}"
            );
            return None;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("Viewer's page did not come up in 15 s: {said:?}");
}

/// A JSON request, and the status and JSON that came back.
fn request(port: u16, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the page answers");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let (head, json) = reply.split_once("\r\n\r\n").expect("HTTP");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, serde_json::from_str(json).unwrap_or(Value::Null))
}

fn window<'a>(viewer: &'a Value, name: &str) -> &'a Value {
    viewer["windows"]
        .as_array()
        .and_then(|w| w.iter().find(|w| w["name"] == name))
        .unwrap_or_else(|| panic!("no window {name} in {viewer}"))
}

fn exits_cleanly(running: &mut Running) {
    let child = &mut running.0;
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if let Ok(Some(status)) = child.try_wait() {
            assert!(status.success(), "Viewer quit with {status}");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("Viewer did not quit within 15 s");
}

/// The owner's acceptance, through the API: a window made with a name,
/// renamed, closed; quit and relaunch — the same windows, open as left.
#[test]
fn windows_are_made_named_and_kept() {
    let dir = scratch("kept");
    let config = dir.join("config.toml");
    let Some((mut viewer, port)) = launch(&config) else {
        return;
    };

    // The first launch opens a window: Viewer 1.
    let (_, v) = request(port, "GET", "/api/v1/viewer", None);
    assert_eq!(v["windows"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(window(&v, "Viewer 1")["state"]["open"], true);

    // A new window asks for its name; a taken one is refused in words.
    let (status, v) = request(
        port,
        "POST",
        "/api/v1/viewer/windows",
        Some(json!({"name": "Program"})),
    );
    assert_eq!(status, 200, "{v}");
    assert_eq!(window(&v, "Program")["state"]["open"], true);
    let (status, refused) = request(
        port,
        "POST",
        "/api/v1/viewer/windows",
        Some(json!({"name": "program"})),
    );
    assert_eq!(status, 400);
    assert!(
        refused["error"].as_str().unwrap().contains("already"),
        "{refused}"
    );

    // Rename window 1; close window 2.
    let (status, v) = request(
        port,
        "PATCH",
        "/api/v1/viewer/windows/1",
        Some(json!({"name": "Wide", "stats": true})),
    );
    assert_eq!(status, 200, "{v}");
    assert_eq!(window(&v, "Wide")["id"], "1");
    assert_eq!(window(&v, "Wide")["stats"], true);
    let (status, v) = request(
        port,
        "PATCH",
        "/api/v1/viewer/windows/2",
        Some(json!({"open": false})),
    );
    assert_eq!(status, 200, "{v}");
    assert_eq!(window(&v, "Program")["state"]["open"], false);

    // The only open window cannot be removed out from under the operator.
    let (status, _) = request(port, "DELETE", "/api/v1/viewer/windows/1", None);
    assert_eq!(status, 400);

    // Quit, and the windows are saved as they were.
    let (status, _) = request(port, "POST", "/api/v1/viewer/quit", None);
    assert_eq!(status, 200);
    exits_cleanly(&mut viewer);
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("viewer.json")).unwrap()).unwrap();
    assert_eq!(saved["next_id"], 3);
    assert_eq!(window(&saved, "Wide")["open"], true);
    assert_eq!(window(&saved, "Program")["open"], false);

    // Relaunch: the same windows, open as left. A termination signal is a
    // quit like any other.
    let Some((mut viewer, port)) = launch(&config) else {
        return;
    };
    let (_, v) = request(port, "GET", "/api/v1/viewer", None);
    assert_eq!(window(&v, "Wide")["state"]["open"], true);
    assert_eq!(window(&v, "Wide")["stats"], true);
    assert_eq!(window(&v, "Program")["state"]["open"], false);
    // SAFETY: a signal to a child this test started and still owns.
    unsafe { libc::kill(viewer.0.id() as libc::pid_t, libc::SIGTERM) };
    exits_cleanly(&mut viewer);
    std::fs::remove_dir_all(dir).ok();
}

/// A second launch brings the running Viewer forward rather than opening
/// a second Viewer (V-06: "a second click on the icon just bringing the
/// app forward is fine").
#[test]
fn a_second_launch_brings_the_first_forward() {
    let dir = scratch("second");
    let config = dir.join("config.toml");
    let Some((mut viewer, port)) = launch(&config) else {
        return;
    };
    let second = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", &config)
        .args(["--no-nmos", "--page-port", &port.to_string()])
        .output()
        .expect("a second viewer-dev");
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already open"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let (_, v) = request(port, "GET", "/api/v1/viewer", None);
    assert_eq!(v["windows"].as_array().map(Vec::len), Some(1));
    let _ = request(port, "POST", "/api/v1/viewer/quit", None);
    exits_cleanly(&mut viewer);
    std::fs::remove_dir_all(dir).ok();
}

/// A Viewer whose stderr has gone — started from a terminal since closed,
/// or by something that piped its words and died — still works and still
/// quits on SIGTERM. Before V-06 made `lunalux_log::say` ignore a failed
/// write, the first line Viewer said after that killed the thread saying
/// it: the control thread, or the one that turns SIGTERM into a quit, and
/// the app stayed up for ever with its windows on the screen.
#[test]
fn a_viewer_whose_stderr_died_still_works_and_quits() {
    let dir = scratch("stderr");
    let config = dir.join("config.toml");
    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", &config)
        .args(["--no-nmos", "--page-port", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer-dev");
    let mut lines = BufReader::new(child.stderr.take().expect("piped")).lines();
    let mut viewer = Running(child);
    let until = Instant::now() + Duration::from_secs(15);
    let mut port = None;
    while port.is_none() && Instant::now() < until {
        match lines.next() {
            Some(Ok(line)) => {
                port = line
                    .split("settings at http://127.0.0.1:")
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches('/').parse::<u16>().ok());
            }
            _ => break,
        }
    }
    let Some(port) = port else {
        eprintln!("SKIPPED: viewer-dev never served its page — no display here?");
        return;
    };
    // The reader goes: every write to Viewer's stderr fails from now on.
    drop(lines);
    // Things that make Viewer say something, and a question after them
    // that only a living control thread can answer.
    for name in ["Two", "Three"] {
        let (status, _) = request(
            port,
            "POST",
            "/api/v1/viewer/windows",
            Some(json!({ "name": name })),
        );
        assert_eq!(status, 200);
    }
    let (status, v) = request(port, "GET", "/api/v1/viewer", None);
    assert_eq!(status, 200);
    assert_eq!(v["windows"].as_array().map(Vec::len), Some(3), "{v}");
    // SAFETY: a signal to a child this test started and still owns.
    unsafe { libc::kill(viewer.0.id() as libc::pid_t, libc::SIGTERM) };
    exits_cleanly(&mut viewer);
    std::fs::remove_dir_all(dir).ok();
}
