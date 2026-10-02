//! P-03's acceptance criterion, automated: "kill -9 the bench, children
//! exit within seconds." `lunalux-bench` itself is the real parent in
//! production (`launcher.rs` appends `--watch-parent <bench's own pid>`
//! to every process it spawns), but the mechanism only cares about the
//! pid, so a stand-in process here proves the same thing without needing
//! a running Bench. See `tests/shutdown.rs` for the same "no display or
//! GPU adapter" skip this test also has to make on a headless runner —
//! only here it means "exited before the kill" rather than "exited with a
//! bad status", since a process that never came up cannot demonstrate
//! anything about watching a parent.

//!
//! The platforms `parent_watch` has a watch on — `kqueue`, and Linux's
//! pidfd since MV-27. Off them the watch is a documented no-op and these
//! tests would assert a feature the binary does not have there (T-02 /
//! the first-ever ubuntu test run, 2026-09-15).
#![cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]

use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

fn viewer_bin() -> &'static str {
    env!("CARGO_BIN_EXE_viewer-dev")
}

/// See `tests/shutdown.rs`'s identical helper for why every LunaLux tool
/// this test starts is pointed at a settings path that does not exist.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

/// Polls `child` with the non-blocking `try_wait` (which also reaps it)
/// every 100 ms and returns whether it had exited within `timeout`.
///
/// Deliberately not a pid-existence check: this test process is the real
/// OS parent of `child`, so an exited-but-unreaped `child` is a zombie —
/// still "there" as far as a raw pid check goes, right up until something
/// calls `wait` on it. `try_wait` is that `wait`.
fn wait_until_exited(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Like [`wait_until_exited`], but keeps the status: *how* a process left
/// is the whole question here.
///
/// The parent-watch path exits `1`. A panic on the way to it leaves `101`
/// (or a signal), and a process that only died because some *other*
/// thread of it fell over on the same broken pipe would look like a pass
/// to a test that asked no more than "is it gone" — which is exactly how
/// P-07's defect hid behind a green suite.
fn exit_status_within(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The status the parent-watch path leaves: `hard_exit(1)`.
const FOLLOWED_ITS_PARENT_DOWN: i32 = 1;

#[test]
fn a_viewer_exits_soon_after_its_watched_parent_is_killed() {
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in parent process");
    let parent_pid = parent.id();

    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "--synthetic",
            "--duration",
            "20",
            "--watch-parent",
            &parent_pid.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer-dev");
    let child_pid = child.id();

    // A grace window for either the window to actually come up, or for
    // `viewer-dev` to decide this machine has no display/GPU adapter and
    // exit on its own — the same "normal state of a headless CI runner"
    // `tests/shutdown.rs` already accommodates. Either way this is not a
    // race against the mechanism under test, only against the viewer's
    // own startup.
    std::thread::sleep(Duration::from_millis(800));
    if matches!(child.try_wait(), Ok(Some(_))) {
        let mut stderr = String::new();
        let _ = child
            .stderr
            .take()
            .expect("stderr piped")
            .read_to_string(&mut stderr);
        let _ = parent.kill();
        let _ = parent.wait();
        let no_environment = [
            "creating the event loop",
            "creating the window",
            "creating a surface for the window",
            "no wgpu adapter available",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        assert!(
            no_environment,
            "viewer-dev exited before the parent-kill for a reason other than \"no \
             display/GPU\", so this test proved nothing about --watch-parent:\n{stderr}"
        );
        eprintln!("SKIPPING: no display or GPU adapter in this environment:\n{stderr}");
        return;
    }

    let _ = parent.kill(); // SIGKILL — a crash, not a quit
    let _ = parent.wait();

    let exited = wait_until_exited(&mut child, Duration::from_secs(10));

    // Clean up either way, then assert.
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        exited,
        "viewer-dev (pid {child_pid}) was still running 10s after its watched parent (pid \
         {parent_pid}) was killed"
    );
}

/// The parent Bench actually is: one that *reads* its child's stderr.
///
/// `launcher.rs` gives every process it starts a piped stderr and drains
/// it on a thread of its own, so a dying Bench does two things at once —
/// the pid the child is watching goes away, and the read end of that pipe
/// closes. `cat` here is both: its stdin is the viewer's stderr, so one
/// `kill -9` reproduces the pair exactly. Its stdout is a file, so the
/// headless skip above can still read why a viewer that never came up
/// never came up.
///
/// P-07: this is the case the viewer could not survive, and the reason
/// the test above passed for months against a parent watch that did not
/// work. `Stdio::null()` never fails a write; a pipe whose reader has
/// died fails every one, `eprintln!` panics on that failure, and the
/// panic unwound the watcher thread one line before its exit. What was
/// left was R-35's ghost: orphaned onto launchd, burning a core, with a
/// `--watch-parent` on its command line naming nothing.
#[test]
fn a_viewer_exits_even_when_its_stderr_died_with_its_parent() {
    let stderr_log = std::env::temp_dir().join(format!(
        "viewer-dev-dies-with-piped-stderr-{}.log",
        std::process::id()
    ));
    let mut parent = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&stderr_log).expect("somewhere to keep the viewer's say"))
        .spawn()
        .expect("spawn a stand-in parent that reads its child's stderr");
    let parent_pid = parent.id();
    let sink = parent.stdin.take().expect("cat's stdin is the pipe");

    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "--synthetic",
            "--duration",
            "20",
            "--watch-parent",
            &parent_pid.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::from(sink))
        .spawn()
        .expect("spawn viewer-dev");
    let child_pid = child.id();

    // Wait for the viewer to say it is *rendering*, not merely for a
    // stretch of wall clock: a debug build on a busy machine can still be
    // starting up 800 ms in, and killing its parent then tests the
    // startup path rather than the watch. `cat` copies straight through
    // (measured at 0.2 s), so this file is a live view of what the viewer
    // has said so far.
    let mut came_up = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&stderr_log)
            .unwrap_or_default()
            .contains("rendering on")
        {
            came_up = true;
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let _ = parent.kill(); // takes the parent and the pipe's reader together
    let _ = parent.wait();

    if !came_up {
        // Same headless allowance as the test above, read from the file
        // `cat` was copying the viewer's stderr into.
        let said = std::fs::read_to_string(&stderr_log).unwrap_or_default();
        let _ = std::fs::remove_file(&stderr_log);
        let no_environment = [
            "creating the event loop",
            "creating the window",
            "creating a surface for the window",
            "no wgpu adapter available",
        ]
        .iter()
        .any(|needle| said.contains(needle));
        assert!(
            no_environment,
            "viewer-dev exited before the parent-kill for a reason other than \"no \
             display/GPU\", so this test proved nothing about --watch-parent:\n{said}"
        );
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("SKIPPING: no display or GPU adapter in this environment:\n{said}");
        return;
    }

    let status = exit_status_within(&mut child, Duration::from_secs(10));

    let _ = child.kill();
    let _ = child.wait();
    let said = std::fs::read_to_string(&stderr_log).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_log);

    let Some(status) = status else {
        panic!(
            "viewer-dev (pid {child_pid}) was still running 10s after its watched parent (pid \
             {parent_pid}) was killed holding the other end of its stderr"
        );
    };
    assert_eq!(
        status.code(),
        Some(FOLLOWED_ITS_PARENT_DOWN),
        "the viewer did leave, but not through the parent watch ({status}) — a panic on the \
         broken pipe can take this process down by accident, which proves nothing about \
         --watch-parent. What it managed to say first:\n{said}"
    );
}

/// A machine's node service on loopback: a `Service` and a `Node` behind a
/// few threads of HTTP, as the wall's `termination.rs` hosts them. What is
/// under test is the Viewer leaving it, not Bench's HTTP.
struct Hosted {
    port: u16,
    service: Arc<Service>,
}

impl Hosted {
    fn start() -> Hosted {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: "Rack 3 Mac".into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        ));
        let service = Arc::new(Service::new(Arc::clone(&node)));
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").expect("a free port"));
        let port = listener.local_addr().unwrap().port();
        for _ in 0..6 {
            let listener = Arc::clone(&listener);
            let service = Arc::clone(&service);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    answer(&service, stream);
                }
            });
        }
        Hosted { port, service }
    }

    /// Every receiver on the node — all of them the Viewer's, here.
    fn receivers(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/receivers").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

fn answer(service: &Arc<Service>, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if raw.len() >= split + 4 + length {
            let body = String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string();
            break (head, body);
        }
    };
    let mut start = head.lines().next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let response = service.respond(&method, &path, Some(&body));
    let payload = response.body.to_string();
    let out = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{payload}",
        response.status,
        payload.len()
    );
    let _ = stream.write_all(out.as_bytes());
}

/// P-08: LunaLux Viewer — the application, with its windows on the node —
/// follows its parent down by its own clean quit (`watch_and_quit`), not
/// `_exit`. `_exit` left every window's receivers on the node, claiming
/// to be there, until their lease ran out.
#[test]
fn a_viewer_app_takes_its_windows_off_the_node_when_its_parent_dies() {
    let host = Hosted::start();
    let dir = std::env::temp_dir().join(format!(
        "lunalux-p08-viewer-parent-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in parent process");
    let parent_pid = parent.id();

    // No source named: the application, with Viewer 1 open (V-05).
    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", dir.join("config.toml"))
        .args(["--page-port", "0"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--watch-parent", &parent_pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer-dev");
    let child_pid = child.id();
    let (tx, said) = mpsc::channel();
    let stderr = child.stderr.take().expect("piped");
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    // Up means its page is served (which waits for an event loop) and its
    // window is on the node. A machine with no display never gets there.
    let mut transcript = Vec::new();
    let mut page_up = false;
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until && !(page_up && !host.receivers().is_empty()) {
        while let Ok(line) = said.try_recv() {
            page_up |= line.contains("settings at http://127.0.0.1:");
            transcript.push(line);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            let _ = parent.kill();
            let _ = parent.wait();
            while let Ok(line) = said.recv_timeout(Duration::from_millis(200)) {
                transcript.push(line);
            }
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("SKIPPING: Viewer exited before it was up — no display here? {transcript:?}");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        page_up && !host.receivers().is_empty(),
        "Viewer did not come up with a window on the node in 15 s: {transcript:?}"
    );

    let _ = parent.kill(); // SIGKILL — a crash, not a quit
    let _ = parent.wait();
    let status = exit_status_within(&mut child, Duration::from_secs(10));
    let _ = child.kill();
    let _ = child.wait();
    while let Ok(line) = said.recv_timeout(Duration::from_millis(200)) {
        transcript.push(line);
    }
    let left = host.receivers();
    let _ = std::fs::remove_dir_all(&dir);

    let Some(status) = status else {
        panic!(
            "Viewer (pid {child_pid}) was still running 10 s after its watched parent (pid \
             {parent_pid}) was killed: {transcript:?}"
        );
    };
    assert!(
        status.success(),
        "Viewer left, but not by its clean quit ({status}): {transcript:?}"
    );
    assert!(
        left.is_empty(),
        "Viewer exited with its windows still on the node — a controller would read them as \
         there until their lease ran out: {left:?}"
    );
    assert!(
        transcript
            .iter()
            .any(|line| line.contains(&format!("parent process {parent_pid} exited"))),
        "Viewer should say it saw its parent go: {transcript:?}"
    );
}
