//! A pattern started from a terminal is a source a controller can route
//! from (UI-04): it registers itself on the machine's node under
//! `<machine>.<label>`, advertises the transport file it really writes,
//! and comes off the node when it stops. `--no-nmos` registers nothing.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP — the
//! shape `lunalux-node-service`'s own `loopback.rs` and the multiviewer's
//! `resend_nmos.rs` use. Bench itself is not started: what is under test is
//! this tool's registration, not Bench's HTTP.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;
use lunalux_ports::free_port;

fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// A settings file that does not exist, so the run takes the defaults and
/// never this machine's own.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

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

    fn sender(&self, label: &str) -> Option<Value> {
        self.senders()
            .into_iter()
            .find(|sender| sender["label"] == label)
    }

    /// What a controller reads at a sender's `manifest_href`.
    fn transport_file(&self, sender: &Value) -> String {
        let href = sender["manifest_href"].as_str().expect("a manifest_href");
        let path = &href[href.find("/x-manifest").expect("a manifest path")..];
        self.service.node().read(path).body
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

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

/// The AUD-01 signal, started from a terminal with a name, is a source on
/// this machine's node — the half of UI-04 that lets a script-started
/// pattern be patched from Connections instead of by hand.
#[test]
fn a_cli_pattern_is_a_named_source_on_the_node_until_it_stops() {
    let host = Hosted::start();
    let dir = std::env::temp_dir().join(format!("lunalux-ui04-advertise-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sdp_path = dir.join("pattern.sdp");
    let dest = format!("127.0.0.1:{}", free_port());

    let mut child = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["bars", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &dest, "--sdp-out", sdp_path.to_str().unwrap()])
        .args(["--with-tone", "--tone-embed", "--tone-ident"])
        .args(["--label", "Channel ID"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "4", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lunalux-pattern");

    until("the pattern to appear on the node", || {
        host.sender("Rack 3 Mac.Channel ID").is_some()
    });
    let sender = host.sender("Rack 3 Mac.Channel ID").unwrap();
    let advertised = host.transport_file(&sender);
    let written = std::fs::read_to_string(&sdp_path).expect("the pattern wrote its SDP");
    assert_eq!(
        advertised.replace("\r\n", "\n").trim(),
        written.replace("\r\n", "\n").trim(),
        "a controller must be handed the file this sender really wrote"
    );
    // Both essences, in the SDI-embed shape, in the one file.
    assert!(advertised.contains("m=video"), "{advertised}");
    assert!(advertised.contains("m=audio"), "{advertised}");
    assert!(advertised.contains("a=ptime:0.125"), "{advertised}");

    let mut stderr = String::new();
    let status = child.wait().expect("the pattern exits");
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .ok();
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains("routable from Connections as Rack 3 Mac.Channel ID"),
        "the terminal should say what a controller will call it: {stderr}"
    );
    // Stopped is gone: a node advertising a stream nobody is sending is
    // the bench-day lie R-35 ended.
    until("the stopped pattern to leave the node", || {
        host.sender("Rack 3 Mac.Channel ID").is_none()
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// `--no-nmos` is a pattern that sends and is on nobody's node — what
/// Bench's own rows use, since Bench advertises them itself.
#[test]
fn no_nmos_registers_nothing() {
    let host = Hosted::start();
    let status = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["bars", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &format!("127.0.0.1:{}", free_port())])
        .args(["--sdp-out", "-", "--no-nmos"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "1.5", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run lunalux-pattern");
    assert!(status.success());
    assert!(host.senders().is_empty(), "{:?}", host.senders());
}

/// Scripts stop a pattern with `kill` and people with Ctrl-C. Either way it
/// leaves the node at once — not a 30-second lease later, claiming all the
/// while to be sending — and it exits cleanly.
#[test]
fn a_killed_pattern_leaves_the_node_at_once() {
    let host = Hosted::start();
    let mut child = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["grid", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &format!("127.0.0.1:{}", free_port())])
        .args(["--sdp-out", "-", "--label", "Stopped by kill"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "30", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lunalux-pattern");
    until("the pattern to appear on the node", || {
        host.sender("Rack 3 Mac.Stopped by kill").is_some()
    });

    let killed = Instant::now();
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success());
    let exit = child.wait().expect("the pattern exits");
    assert!(exit.success(), "a first SIGTERM is a clean stop: {exit:?}");
    until("the killed pattern to leave the node", || {
        host.sender("Rack 3 Mac.Stopped by kill").is_none()
    });
    assert!(
        killed.elapsed() < Duration::from_secs(5),
        "it left the node {:?} after the kill — a lease's worth, not at once",
        killed.elapsed()
    );
}

/// N-19: one TERM, and the run is gone within 2.5 s with its lease given
/// back — started the way the engine starts one, with the stop signals
/// held (MV-20), for the picture's frame loop and the tone's.
#[test]
fn one_term_stops_a_run_and_gives_its_lease_back_within_the_bound() {
    let host = Hosted::start();
    for (label, command) in [
        (
            "Stopped grid",
            &[
                "grid",
                "--size",
                "64x36",
                "--rate",
                "30",
                "--overlay",
                "off",
            ][..],
        ),
        ("Stopped tone", &["tone"][..]),
    ] {
        let mut child = spawn_with_stops_held(
            Command::new(pattern_bin())
                .env("LUNALUX_CONFIG", no_settings_file())
                .args(command)
                .args(["--dest", &format!("127.0.0.1:{}", free_port())])
                .args(["--sdp-out", "-", "--label", label])
                .args(["--node-service-port", &host.port.to_string()])
                .args(["--duration", "30"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped()),
        );
        let advertised = format!("Rack 3 Mac.{label}");
        until("the pattern to appear on the node", || {
            host.sender(&advertised).is_some()
        });
        std::thread::sleep(Duration::from_secs(1));

        // SAFETY: a signal to a child this test started and has not reaped.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let asked = Instant::now();
        let exit = loop {
            if let Some(exit) = child.try_wait().expect("waitable") {
                break exit;
            }
            if asked.elapsed() > Duration::from_millis(2500) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: still running 2.5 s after one SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .ok();
        assert!(
            exit.success(),
            "{label}: a first SIGTERM is a clean stop: {exit:?} {stderr}"
        );
        assert!(
            host.sender(&advertised).is_none(),
            "{label}: the process is gone and the node still advertises it"
        );
    }
}

/// Spawns `command` the way the engine does: from a thread holding TERM,
/// INT and HUP. Only this thread's mask changes, and it is put back.
fn spawn_with_stops_held(command: &mut Command) -> std::process::Child {
    // SAFETY: a set initialised by `sigemptyset` and filled by
    // `sigaddset`; `pthread_sigmask` changes only the calling thread.
    unsafe {
        let mut held: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut held);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut held, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &held, &mut before);
        let child = command.spawn();
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        child.expect("spawn lunalux-pattern")
    }
}
