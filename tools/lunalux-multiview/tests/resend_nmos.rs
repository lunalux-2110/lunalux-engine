//! The wall's sender as an NMOS citizen: it advertises itself, a
//! controller starts and stops the transmission over IS-05, and quitting
//! takes it off the machine's node.
//!
//! The half of MV-02's acceptance that is about *control* rather than
//! pixels. The pixels are `lunalux-view`'s `wall_round_trip` (exact, in the
//! gate) and `scripts/mv02-resend-acceptance.sh` (a real codec at 1080p60,
//! two processes).
//!
//! # Why the transmission is checked with counters, not with a flag
//!
//! "Disable stops the re-send" could be satisfied by a boolean that
//! nothing reads. So this drives the sink the render thread drives —
//! `acquire`, `submit`, and the `wants_frames` gate between them — and
//! asserts on `frames_sent`, which only moves if packets really went out.
//! A disabled sender that kept sending, or an enabled one that stopped,
//! fails here.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP — the
//! shape `lunalux-node-service`'s own `loopback.rs` uses, and the shape
//! Bench serves with. Bench itself is not started: what is under test is
//! this tool's client, not Bench's HTTP.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

// The tool's own module, compiled into this test binary. A binary crate
// has no library target to depend on, and copying the module would be
// testing a copy — so it is included, and the parts the *tool* uses but a
// control test does not are allowed to look unused here.
#[path = "../src/clock.rs"]
#[allow(dead_code)]
mod clock;
#[path = "../src/nmos_sender.rs"]
#[allow(dead_code)]
mod nmos_sender;
#[path = "../src/resend.rs"]
#[allow(dead_code)]
mod resend;
use lunalux_ports::free_port;

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

/// Small: this test is about control, and an identity codec emits the
/// whole planar frame. 160x90 is 86 400 bytes a frame, which a loopback
/// socket carries without the pool sizing becoming the subject.
const WIDTH: u32 = 160;
const HEIGHT: u32 = 90;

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
            // The registry loads a whole directory, and `deps/` is where
            // cargo put it. Loading in place rather than staging a copy:
            // this test is about IS-05, and the staging discipline is
            // exercised where it belongs (`codec_acceptance`).
            return dir;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

fn options(port: u16, dest: u16, enabled: bool) -> resend::ReSendOptions {
    resend::ReSendOptions {
        destination: SocketAddrV4::new(Ipv4Addr::LOCALHOST, dest),
        interface: None,
        width: WIDTH,
        height: HEIGHT,
        fps: 30,
        bpp_x1000: 4000,
        codec_dir: Some(codec_dir()),
        codec: "null".to_string(),
        key: "wall".to_string(),
        label: "Multiview 1 · PGM".to_string(),
        labels: true,
        no_nmos: false,
        node_service_port: port,
        start_enabled: enabled,
        large_packets: false,
    }
}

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
        // Several, so a parked long poll never starves the rest — the same
        // reason Bench serves with more than one.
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

    fn node(&self) -> &Arc<Node> {
        self.service.node()
    }

    fn advertised_sender(&self, label: &str) -> Option<Value> {
        let body = self.node().read("/x-nmos/node/v1.3/senders").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|sender| sender["label"] == format!("{MACHINE} · {label}"))
    }

    /// A controller enables or disables the wall.
    fn set_transmitting(&self, sender_id: &str, on: bool) {
        let answer = self.node().respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{sender_id}/staged"),
            Some(
                &json!({ "master_enable": on, "activation": { "mode": "activate_immediate" } })
                    .to_string(),
            ),
        );
        assert!(
            (200..300).contains(&answer.response.status),
            "the patch was refused: {}",
            answer.response.body
        );
        for change in &answer.sender_changes {
            self.service.claim_sender_change(change);
        }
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
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited eight seconds for {what}");
}

/// Compose nothing and submit a frame, the way the render thread does —
/// through the sink, and only when the sink says it wants one.
///
/// The planes are left as they are (black, or whatever the last pass put
/// there): this test is about whether frames *move*, and what is in them
/// is `wall_round_trip`'s subject.
fn pump(sink: &dyn lunalux_view::resend::WallSink, frames: usize) {
    for _ in 0..frames {
        if !sink.wants_frames() {
            // The render thread's gate, exactly: a disabled sink is not
            // composed into, so nothing is acquired and nothing submitted.
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let Some(frame) = sink.acquire() else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        sink.submit(frame);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_controller_starts_and_stops_the_wall_over_is05() {
    let hosted = Hosted::start();
    let resend = resend::Resend::start(&options(hosted.port, free_port(), false))
        .expect("the wall's sender starts");
    let sink = resend.sink();

    // 1. It advertises itself before it has sent a packet, with nothing
    //    typed anywhere — the O-03 pattern, on a wall.
    until("the wall to appear in the node's IS-04", || {
        hosted.advertised_sender("Multiview 1 · PGM").is_some()
    });
    let advertised = hosted
        .advertised_sender("Multiview 1 · PGM")
        .expect("just waited for it");
    let sender_id = advertised["id"].as_str().expect("an id").to_string();

    // Starting idle means idle: a sender waiting for a controller has sent
    // nothing, and `--resend-idle` would be a lie otherwise.
    assert!(!resend.enabled());
    pump(sink.as_ref(), 20);
    assert_eq!(
        resend.stats().frames_sent,
        0,
        "a sender nobody has enabled must not be transmitting"
    );

    // 2. A controller's activation starts the transmission — and the
    //    counters, not a flag, are what says so.
    hosted.set_transmitting(&sender_id, true);
    until("the wall to be told to transmit", || resend.enabled());
    pump(sink.as_ref(), 40);
    until("frames to reach the wire", || {
        resend.stats().frames_sent > 0
    });
    let while_on = resend.stats().frames_sent;
    assert!(
        while_on > 0,
        "an enabled sender sent nothing: {} frames submitted",
        resend.submitted()
    );

    // 3. A deactivation stops a transmission that had really been going.
    hosted.set_transmitting(&sender_id, false);
    until("the wall to be told to stop", || !resend.enabled());
    // Let anything already queued reach the wire before the count is
    // taken, so what is measured is "nothing new", not "nothing in
    // flight".
    std::thread::sleep(Duration::from_millis(300));
    let at_stop = resend.stats().frames_sent;
    pump(sink.as_ref(), 40);
    assert_eq!(
        resend.stats().frames_sent,
        at_stop,
        "a disabled sender kept transmitting: {at_stop} frames at the stop and {} after it",
        resend.stats().frames_sent
    );

    // 4. ...and enabling it again resumes, which is the half a latch would
    //    fail.
    hosted.set_transmitting(&sender_id, true);
    until("the wall to be told to transmit again", || resend.enabled());
    pump(sink.as_ref(), 40);
    until("frames to flow again", || {
        resend.stats().frames_sent > at_stop
    });

    // 5. Quitting takes it off the machine's node rather than leaving a
    //    ghost advertising a stream nobody is sending. (A `kill -9`
    //    instead leaves it until the lease expires — R-35's promise, which
    //    is `lunalux-node-service`'s and is measured there, not re-measured
    //    here at the cost of a 45-second run.)
    drop(sink);
    drop(resend);
    until("the wall to come off the node", || {
        hosted.advertised_sender("Multiview 1 · PGM").is_none()
    });
}

#[test]
fn with_no_node_service_the_wall_still_sends_where_it_was_told() {
    // ADR 0022's honest-degradation rule, and the manual path staying
    // first-class: a machine with no Bench running has no NMOS presence,
    // and the wall goes where `--resend-dest` says regardless. The port
    // here answers nothing at all.
    let dead = free_port();
    let resend = resend::Resend::start(&options(dead, free_port(), true))
        .expect("a wall with no node service still starts");
    let sink = resend.sink();
    assert!(
        resend.enabled(),
        "with nothing to tell it otherwise, a wall told to send is sending"
    );
    pump(sink.as_ref(), 40);
    until("frames to reach the wire with no node in sight", || {
        resend.stats().frames_sent > 0
    });
}

/// TR-10: the compressed output takes large packets. Its file declares
/// the datagram — `MAXUDP=8020`, ADR 0035's one size, as the uncompressed
/// output's does — and a standard one says nothing; both still send.
#[test]
fn the_compressed_output_declares_its_large_packets() {
    let dead = free_port();
    let standard = resend::Resend::start(&options(dead, free_port(), true))
        .expect("a standard compressed output starts");
    assert!(!standard.sdp().contains("MAXUDP"), "{}", standard.sdp());
    drop(standard);

    let mut large = options(dead, free_port(), true);
    large.large_packets = true;
    let resend = resend::Resend::start(&large).expect("a large-packet compressed output starts");
    let sdp = resend.sdp();
    assert!(sdp.contains("MAXUDP=8020"), "{sdp}");
    pump(resend.sink().as_ref(), 40);
    until("a large-packet compressed output to send", || {
        resend.stats().frames_sent > 0
    });
}

/// **R-35, on the wall's sender: `kill -9` clears it within the lease
/// window.** Ignored by default — it takes about as long as the lease
/// does, which is past this project's 45-second cap on an unattended run,
/// so it is a measurement a person starts:
///
/// ```text
/// cargo test --release -p lunalux-multiview --test resend_nmos -- \
///     --ignored --nocapture kill_9
/// ```
///
/// # Why this is a child process and not a dropped struct
///
/// The graceful path — quitting, which deregisters — is already covered
/// above, and it exercises `Drop`. This is the *other* path, and the only
/// honest way to test it is to have something that cannot run a destructor:
/// a real process, holding a real lease, sent a real `SIGKILL`. A test that
/// simulated the crash by leaking the client would be testing the
/// simulation.
///
/// # Why the host's timing is production's
///
/// `Service::with_timing` exists so a test can watch an attachment expire
/// without waiting half a minute, and using it here would measure a number
/// that answers nothing: the question is how long an operator's controller
/// shows a ghost, and that is the real 30-second lease
/// (`service::DEFAULT_LEASE`) swept on Bench's real 3-second cadence
/// (`app::POLL_INTERVAL`). So this harness is Bench's timing, and the
/// figure it prints is comparable with N-03's 43 s and O-03's 46 s.
///
/// **Measured on prawnstar, 2026-09-15: 47.7 s.**
///
/// One incidental thing the run shows, worth not being surprised by: the
/// codec directory here is cargo's own `deps/`, so the registry walks a
/// dozen proc-macro dylibs on the way to the null codec and skips each by
/// name ("exports no `lunalux_codec_describe_v1`"). That is the loader
/// holding up its end of ADR 0015's containment rule in the noisiest
/// possible way, and it is a fair thing to watch it do.
#[test]
#[ignore = "takes about a lease (~35s) — past the 45s unattended cap, so a person starts it"]
fn kill_9_clears_the_wall_from_the_node_within_the_lease_window() {
    let hosted = Hosted::start();
    // Bench's own reconcile loop, at Bench's own cadence: a lease does not
    // expire on its own, it expires when the host next looks.
    {
        let service = Arc::clone(&hosted.service);
        std::thread::spawn(move || loop {
            for note in service.sweep() {
                eprintln!("  host: {note}");
            }
            std::thread::sleep(Duration::from_secs(3));
        });
    }

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args([
            "--layout",
            "2x2",
            "--no-nmos",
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
            "--duration",
            // Far longer than this test needs: the run must still be alive
            // when it is killed, or what is measured is a clean exit.
            "300",
        ])
        // So the child reads built-in defaults rather than this developer's
        // own settings, which no other machine could reproduce.
        .env(
            "LUNALUX_CONFIG",
            "/tmp/lunalux-tests-deliberately-absent-settings.toml",
        )
        .spawn()
        .expect("the multiviewer binary runs");

    // It advertises itself before it has sent a packet — nothing typed.
    until("the wall to appear in the node's IS-04", || {
        hosted.advertised_sender("Multiview 1 · PGM").is_some()
    });
    eprintln!("the wall is on the node; killing it with SIGKILL");

    // SIGKILL: no destructor, no deregistration, no goodbye. Exactly what
    // a crash looks like to a host, which is the point of a lease
    // (ADR 0022 §5).
    let killed = Instant::now();
    child.kill().expect("SIGKILL reaches the child");
    let _ = child.wait();

    // The lease is 30 s and the host sweeps every 3 s, so this waits
    // rather more than either. A generous ceiling on purpose: what is
    // being measured is the elapsed time, and a deadline tight enough to
    // be a second assertion would make the test flaky on a busy machine
    // without saying anything the number does not.
    let deadline = killed + Duration::from_secs(90);
    while hosted.advertised_sender("Multiview 1 · PGM").is_some() {
        assert!(
            Instant::now() < deadline,
            "90 seconds after kill -9 the node is still advertising the wall — a controller \
             would show a sender that nothing is behind"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let took = killed.elapsed();

    eprintln!(
        "\n  R-35, the wall's sender: kill -9 cleared it in {:.1} s \
         (lease {} s, host sweeping every 3 s)\n",
        took.as_secs_f64(),
        lunalux_node_service::DEFAULT_LEASE.as_secs(),
    );
    assert!(
        took <= Duration::from_secs(60),
        "the sender took {:.1} s to come off the node, which is well past a 30 s lease plus a \
         3 s sweep — something is renewing a lease for a process that is gone",
        took.as_secs_f64()
    );
}
