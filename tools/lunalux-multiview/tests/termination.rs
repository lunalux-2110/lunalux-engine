//! MV-24: the wall leaves the network when it is told to stop.
//!
//! Before this, `lunalux-multiview` had no signal path at all: `SIGTERM` —
//! a `systemctl stop`, a logout, the uninstaller, or a script — ended it
//! at once by default action, and its tiles and output stayed on the node
//! claiming to be there until their 30 s lease ran out (N-19's finding).
//! This is the real binary, the way N-19's own acceptance test is: a wall
//! with an output on, `SIGTERM`, and the clock on both how fast it exits
//! and how fast the node clears — no lease wait, unlike `kill -9`'s test in
//! `resend_nmos.rs`, because a clean quit deregisters immediately rather
//! than waiting to be swept.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP, exactly
//! as `resend_nmos.rs` and `tile_caps.rs` host them. Bench itself is not
//! started: what is under test is this tool's own signal handling, not
//! Bench's HTTP.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;
use lunalux_ports::free_port;

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

/// The description every tile is registered with starts with this (as
/// `tile_caps.rs` filters them).
const TILE: &str = "A tile of the LunaLux multiviewer";

/// What a controller calls the wall's compressed output.
const SENDER_LABEL: &str = "Multiview 1 · PGM";

/// A host: a node, the registration service, and enough HTTP to reach them.
struct Hosted {
    port: u16,
    service: Arc<Service>,
}

impl Hosted {
    fn start() -> Hosted {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: MACHINE.into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        ));
        let service = Arc::new(Service::new(Arc::clone(&node)));
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let listener = Arc::new(listener);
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

    fn senders(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/senders").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn advertised_sender(&self, label: &str) -> Option<Value> {
        self.senders()
            .into_iter()
            .find(|sender| sender["label"] == format!("{MACHINE} · {label}"))
    }

    /// The wall's tiles' sound receivers (MV-11) the node still
    /// advertises.
    fn sounds(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/receivers").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|receiver| {
                receiver["description"]
                    .as_str()
                    .is_some_and(|d| d.starts_with(TILE) && d.ends_with("/Audio"))
            })
            .collect()
    }

    /// The wall's tiles the node still advertises as receivers.
    fn tiles(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/receivers").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|receiver| {
                receiver["description"]
                    .as_str()
                    // A tile's picture; its sound (MV-11) says `/Audio`.
                    .is_some_and(|d| d.starts_with(TILE) && !d.ends_with("/Audio"))
            })
            .collect()
    }
}

fn answer(service: &Arc<Service>, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => return,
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
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: \
         {}\r\n\r\n{payload}",
        response.status,
        payload.len()
    );
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

/// Where the null codec's dylib was built for this run.
fn codec_dir() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!(
        "liblunalux_codec_null.{}",
        lunalux_codec_host::PLUGIN_EXTENSION
    );
    for _ in 0..3 {
        if dir.join(&name).is_file() {
            return dir;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// A wall this test started, killed if the test fails before it quits — so
/// a failed assertion never leaves a window or a socket behind.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// The words `lunalux_view::app`'s `event_loop()` says when this machine
/// has no display to open a window on (a bare SSH session, the shape
/// `linux-gate.sh` runs in) — the one failure this test treats as a skip
/// rather than a failure, exactly as `viewer_app.rs`'s `launch()` does for
/// the same machine shape. It can arrive on the wall's stderr **at any
/// point**, including after a `SIGTERM` this test sent for an unrelated
/// reason: registering the wall's output and tiles happens before
/// `app::run` ever tries to open a window, so a headless box can look
/// alive — long enough for this test to reach the signal — and only then
/// fail to create the window it was never going to get.
const NO_DISPLAY: &str = "creating the event loop";

/// Drain whatever `said` has queued into `transcript`.
fn drain(said: &mpsc::Receiver<String>, transcript: &mut Vec<String>) {
    while let Ok(line) = said.try_recv() {
        transcript.push(line);
    }
}

/// `true` once [`NO_DISPLAY`] has shown up anywhere in `transcript`.
fn no_display(transcript: &[String]) -> bool {
    transcript.iter().any(|line| line.contains(NO_DISPLAY))
}

/// Wait for `ready`, or notice the wall has already gone: `false` for
/// [`NO_DISPLAY`] (the caller's cue to skip the rest of the test), a panic
/// with `transcript` for anything else.
fn until_ready_or_gone(
    what: &str,
    running: &mut Running,
    said: &mpsc::Receiver<String>,
    transcript: &mut Vec<String>,
    mut ready: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        drain(said, transcript);
        if ready() {
            return true;
        }
        if let Some(status) = running.0.try_wait().expect("waitable") {
            std::thread::sleep(Duration::from_millis(200));
            drain(said, transcript);
            if no_display(transcript) {
                return false;
            }
            panic!("the wall exited ({status}) before {what}: {transcript:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited eight seconds for {what}: {transcript:?}");
}

/// Starts a wall with an output on and its tiles on `hosted`'s node, plus
/// `extra` flags, with its stderr arriving line by line on the receiver.
fn start_wall(hosted: &Hosted, extra: &[&str]) -> (Running, mpsc::Receiver<String>) {
    let child = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args([
            "--layout",
            "2x2",
            "--synthetic",
            "1",
            "--resend",
            "--resend-dest",
            &format!("127.0.0.1:{}", free_port()),
            "--resend-size",
            "320x180",
            "--codec",
            "null",
            "--codec-dir",
            &codec_dir().display().to_string(),
            "--node-service-port",
            &hosted.port.to_string(),
            // Far longer than any test here needs: the run must still be
            // alive when it is told to stop, or what is measured is a
            // natural exit rather than the path under test.
            "--duration",
            "300",
        ])
        .args(extra)
        // No `--no-nmos`: this run's tiles register over the node service
        // too, so both halves of the acceptance ("its outputs and tiles are
        // gone from Connections") are on the node to be watched leaving it.
        .env(
            "LUNALUX_CONFIG",
            "/tmp/lunalux-tests-deliberately-absent-settings.toml",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the multiviewer binary runs");
    let mut running = Running(child);
    let stderr = running.0.stderr.take().expect("piped");
    let (tx, said) = mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            let _ = tx.send(line);
        }
    });
    (running, said)
}

/// Waits for the wall's output and its four tiles (and their sound) to be
/// on the node: `false` for [`NO_DISPLAY`], as [`until_ready_or_gone`].
fn until_on_the_node(
    hosted: &Hosted,
    running: &mut Running,
    said: &mpsc::Receiver<String>,
    transcript: &mut Vec<String>,
) -> bool {
    until_ready_or_gone(
        "the wall's output to appear in the node's IS-04",
        running,
        said,
        transcript,
        || hosted.advertised_sender(SENDER_LABEL).is_some(),
    ) && until_ready_or_gone(
        "the wall's four tiles to appear in the node's IS-04",
        running,
        said,
        transcript,
        || hosted.tiles().len() == 4 && hosted.sounds().len() == 4,
    )
}

/// Waits up to 5 s for the wall to exit, then asserts it left with 0
/// within 2 s of `asked` and took its output, tiles and sound off the
/// node. `false` for [`NO_DISPLAY`].
fn quit_cleanly_within_two_seconds(
    why: &str,
    asked: Instant,
    hosted: &Hosted,
    running: &mut Running,
    said: &mpsc::Receiver<String>,
    transcript: &mut Vec<String>,
) -> bool {
    let status = loop {
        drain(said, transcript);
        if let Some(status) = running.0.try_wait().expect("waitable") {
            break status;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "the wall did not exit within 5 s of {why}: {transcript:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let took = asked.elapsed();
    std::thread::sleep(Duration::from_millis(200));
    drain(said, transcript);
    if no_display(transcript) {
        // The event loop failed on its own, in the same window as the
        // stop — this machine was never going to prove the window half
        // of this test either way (see `NO_DISPLAY`'s doc comment).
        return false;
    }
    assert!(
        status.success(),
        "the wall exited with {status}, not 0: {transcript:?}"
    );
    assert!(
        took <= Duration::from_secs(2),
        "the wall took {took:?} to exit after {why}, past the 2 s the acceptance asks for"
    );

    // Off the node — a clean quit deregisters immediately, unlike
    // `kill -9`, which only clears once the 30 s lease is swept
    // (`resend_nmos.rs`'s own test of that path).
    assert!(
        hosted.advertised_sender(SENDER_LABEL).is_none(),
        "the wall's output is still on the node after it quit"
    );
    assert!(
        hosted.tiles().is_empty(),
        "the wall's tiles are still on the node after it quit: {:?}",
        hosted.tiles()
    );
    assert!(
        hosted.sounds().is_empty(),
        "the tiles' sound receivers are still on the node after it quit: {:?}",
        hosted.sounds()
    );
    true
}

/// **MV-24's acceptance**: a wall with an output on, `SIGTERM`, exit 0
/// within 2 s, off the node.
#[test]
fn sigterm_is_a_clean_quit_off_the_node_within_two_seconds() {
    let hosted = Hosted::start();
    let (mut running, said) = start_wall(&hosted, &[]);
    let mut transcript = Vec::new();

    if !until_on_the_node(&hosted, &mut running, &said, &mut transcript) {
        eprintln!("SKIPPED: this machine cannot open a wall window: {transcript:?}");
        return;
    }

    // SAFETY: a signal to a child this test started and still owns.
    let asked = Instant::now();
    unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) };

    if !quit_cleanly_within_two_seconds(
        "SIGTERM",
        asked,
        &hosted,
        &mut running,
        &said,
        &mut transcript,
    ) {
        eprintln!("SKIPPED: this machine cannot open a wall window: {transcript:?}");
    }
}

/// **MV-27's acceptance**: a wall started `--watch-parent` of a process
/// that then dies leaves the node and exits within 2 s, as on a signal —
/// on Linux (a pidfd) as on macOS (`kqueue`). The parent is a `sleep`
/// this test owns, standing in for an engine stopped by hand; the wall is
/// headless, as the engine starts it (MV-14), so a box with no display
/// proves this too.
#[test]
fn a_wall_quits_cleanly_when_the_process_it_watches_dies() {
    let hosted = Hosted::start();
    let mut parent = Command::new("sleep")
        .arg("300")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep runs");
    let parent_pid = parent.id().to_string();
    let (mut running, said) = start_wall(&hosted, &["--headless", "--watch-parent", &parent_pid]);
    let mut transcript = Vec::new();

    let on = until_on_the_node(&hosted, &mut running, &said, &mut transcript);
    if !on {
        let _ = parent.kill();
        let _ = parent.wait();
        eprintln!("SKIPPED: this machine cannot run a wall: {transcript:?}");
        return;
    }

    // `kill -9`: the engine gets no say in it, the shape the watch is for.
    // Not reaped yet on purpose — the watch must fire on the exit, not on
    // whoever collects the zombie.
    let asked = Instant::now();
    parent.kill().expect("the stand-in parent can be killed");

    let quit = quit_cleanly_within_two_seconds(
        "its parent dying",
        asked,
        &hosted,
        &mut running,
        &said,
        &mut transcript,
    );
    let _ = parent.wait();
    assert!(
        quit,
        "a headless wall should never need a display: {transcript:?}"
    );
    assert!(
        transcript
            .iter()
            .any(|line| line.contains(&format!("parent process {parent_pid} exited"))),
        "the wall quit, but not because it saw its parent go: {transcript:?}"
    );
}
