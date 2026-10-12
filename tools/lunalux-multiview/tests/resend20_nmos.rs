//! The uncompressed wall as an NMOS citizen, and **the two re-sends as two
//! independent ones**.
//!
//! MV-02 proved a controller can start and stop the compressed wall. MV-06
//! adds a second sender beside it, and the claim that matters is the one
//! no single-sender test can make: a controller routing or stopping one
//! wall does not touch the other. Both run at once; either runs alone.
//!
//! The pixels are `lunalux-view`'s `wall_20_pgroups` (exact, in the gate)
//! and `scripts/mv06-resend20-acceptance.sh` (two real processes, a plain
//! -20 receiver at 1080p60). This file is about *control*.
//!
//! # Why the transmission is checked with counters, not with a flag
//!
//! "Disable stops the re-send" could be satisfied by a boolean that
//! nothing reads. So this drives the sink the render thread drives —
//! `acquire`, `submit`, and the `wants_frames` gate between them — and
//! asserts on `frames_sent`, which only moves if packets really went out.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP, exactly
//! as `resend_nmos.rs` hosts them. Bench itself is not started: what is
//! under test is this tool's client, not Bench's HTTP.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

// The tool's own modules, compiled into this test binary. A binary crate
// has no library target to depend on, and copying the modules would be
// testing a copy — so they are included, and the parts the *tool* uses but
// a control test does not are allowed to look unused here.
#[path = "../src/clock.rs"]
#[allow(dead_code)]
mod clock;
#[path = "../src/nmos_sender.rs"]
#[allow(dead_code)]
mod nmos_sender;
#[path = "../src/resend.rs"]
#[allow(dead_code)]
mod resend;
#[path = "../src/resend20.rs"]
#[allow(dead_code)]
mod resend20;
use lunalux_ports::free_port;

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

/// Small: this test is about control, and an uncompressed 160x90 frame is
/// 72 000 bytes, which a loopback socket carries without the pool sizing
/// becoming the subject.
const WIDTH: u32 = 160;
const HEIGHT: u32 = 90;

/// What a controller calls the two walls here.
const RAW: &str = "Multiview 1 · PGM raw";
const CODED: &str = "Multiview 1 · PGM";

/// Where the null codec's dylib was built for this run — needed only by
/// the *compressed* re-send, which the independence test runs beside this
/// one. The -20 path loads no codec at all, which is its whole point.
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

fn options20(port: u16, dest: u16, enabled: bool) -> resend20::ReSend20Options {
    resend20::ReSend20Options {
        destination: SocketAddrV4::new(Ipv4Addr::LOCALHOST, dest),
        interface: None,
        width: WIDTH,
        height: HEIGHT,
        fps: 30,
        key: "wall20".to_string(),
        label: RAW.to_string(),
        labels: true,
        no_nmos: false,
        node_service_port: port,
        start_enabled: enabled,
        large_packets: false,
    }
}

fn options_coded(port: u16, dest: u16, enabled: bool) -> resend::ReSendOptions {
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
        label: CODED.to_string(),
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

    fn sender_id(&self, label: &str) -> String {
        self.advertised_sender(label)
            .unwrap_or_else(|| panic!("{label} is not on the node"))["id"]
            .as_str()
            .expect("an id")
            .to_string()
    }

    /// A controller enables or disables one wall.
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
/// is `wall_20_pgroups`'s subject.
fn pump(sinks: &[&dyn lunalux_view::resend::WallSink], frames: usize) {
    for _ in 0..frames {
        for sink in sinks {
            if !sink.wants_frames() {
                // The render thread's gate, exactly: a disabled sink is
                // not composed into, so nothing is acquired and nothing
                // submitted.
                continue;
            }
            let Some(frame) = sink.acquire() else {
                continue;
            };
            sink.submit(frame);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_controller_starts_and_stops_the_raw_wall_over_is05() {
    let hosted = Hosted::start();
    let resend20 = resend20::ReSend20::start(&options20(hosted.port, free_port(), false))
        .expect("the wall's -20 sender starts");
    let sink = resend20.sink();

    // 1. It advertises itself before it has sent a packet, with nothing
    //    typed anywhere — the O-03 pattern, on the raw wall.
    until("the raw wall to appear in the node's IS-04", || {
        hosted.advertised_sender(RAW).is_some()
    });
    let sender_id = hosted.sender_id(RAW);

    // Starting idle means idle: `--resend20-idle` would be a lie
    // otherwise.
    assert!(!resend20.enabled());
    pump(&[sink.as_ref()], 20);
    assert_eq!(
        resend20.stats().frames_sent,
        0,
        "a sender nobody has enabled must not be transmitting"
    );

    // 2. A controller's activation starts the transmission — and the
    //    counters, not a flag, are what says so.
    hosted.set_transmitting(&sender_id, true);
    until("the raw wall to be told to transmit", || resend20.enabled());
    pump(&[sink.as_ref()], 40);
    until("frames to reach the wire", || {
        resend20.stats().frames_sent > 0
    });

    // 3. A deactivation stops a transmission that had really been going.
    hosted.set_transmitting(&sender_id, false);
    until("the raw wall to be told to stop", || !resend20.enabled());
    // Let anything already queued reach the wire before the count is
    // taken, so what is measured is "nothing new", not "nothing in
    // flight".
    std::thread::sleep(Duration::from_millis(400));
    let at_stop = resend20.stats().frames_sent;
    pump(&[sink.as_ref()], 40);
    assert_eq!(
        resend20.stats().frames_sent,
        at_stop,
        "a disabled sender kept transmitting: {at_stop} frames at the stop and {} after it",
        resend20.stats().frames_sent
    );

    // 4. ...and enabling it again resumes, which is the half a latch would
    //    fail.
    hosted.set_transmitting(&sender_id, true);
    until("the raw wall to be told to transmit again", || {
        resend20.enabled()
    });
    pump(&[sink.as_ref()], 40);
    until("frames to flow again", || {
        resend20.stats().frames_sent > at_stop
    });

    // 5. Quitting takes it off the machine's node rather than leaving a
    //    ghost advertising a stream nobody is sending.
    drop(sink);
    drop(resend20);
    until("the raw wall to come off the node", || {
        hosted.advertised_sender(RAW).is_none()
    });
}

#[test]
fn the_two_walls_are_routed_independently() {
    // **MV-06's own claim**, and the one no single-sender test can make: a
    // controller sees two sources, and stopping one leaves the other
    // sending. Both are registered on one node, through one client, from
    // one process — which is exactly the arrangement in which a shared
    // flag or a shared key would go unnoticed until a bench day.
    let hosted = Hosted::start();
    let coded = resend::Resend::start(&options_coded(hosted.port, free_port(), true))
        .expect("the compressed wall's sender starts");
    let raw = resend20::ReSend20::start(&options20(hosted.port, free_port(), true))
        .expect("the raw wall's sender starts");
    let (coded_sink, raw_sink) = (coded.sink(), raw.sink());
    let sinks: [&dyn lunalux_view::resend::WallSink; 2] = [coded_sink.as_ref(), raw_sink.as_ref()];

    // Two senders, two identities, two entries in a controller's list.
    until("both walls to appear in the node's IS-04", || {
        hosted.advertised_sender(CODED).is_some() && hosted.advertised_sender(RAW).is_some()
    });
    let (coded_id, raw_id) = (hosted.sender_id(CODED), hosted.sender_id(RAW));
    assert_ne!(
        coded_id, raw_id,
        "the two re-sends registered as one sender, so a controller cannot route them apart"
    );

    // Both are sending.
    pump(&sinks, 40);
    until("both walls to reach the wire", || {
        coded.stats().frames_sent > 0 && raw.stats().frames_sent > 0
    });

    // Stop the *compressed* one. The raw one must not notice.
    hosted.set_transmitting(&coded_id, false);
    until("the compressed wall to be told to stop", || {
        !coded.enabled()
    });
    std::thread::sleep(Duration::from_millis(400));
    let coded_at_stop = coded.stats().frames_sent;
    let raw_at_stop = raw.stats().frames_sent;
    pump(&sinks, 40);
    assert_eq!(
        coded.stats().frames_sent,
        coded_at_stop,
        "the compressed wall kept sending after a controller stopped it"
    );
    assert!(
        raw.stats().frames_sent > raw_at_stop,
        "stopping the compressed wall stopped the raw one too: {raw_at_stop} frames at the stop \
         and {} after it. They are two senders and a controller routes them apart. (raw: \
         enabled {}, {} submitted by the pump, {})",
        raw.stats().frames_sent,
        raw.enabled(),
        raw.submitted(),
        raw.budget().line(),
    );
    assert!(
        raw.enabled(),
        "the raw wall's IS-05 state followed the compressed wall's"
    );

    // And the other way round, which is the half a shared flag would still
    // pass: stop the raw one, and the compressed one comes back on its own
    // activation.
    hosted.set_transmitting(&raw_id, false);
    hosted.set_transmitting(&coded_id, true);
    until("the walls to swap states", || {
        !raw.enabled() && coded.enabled()
    });
    std::thread::sleep(Duration::from_millis(400));
    let raw_at_stop = raw.stats().frames_sent;
    let coded_at_stop = coded.stats().frames_sent;
    pump(&sinks, 40);
    assert_eq!(
        raw.stats().frames_sent,
        raw_at_stop,
        "the raw wall kept sending after a controller stopped it"
    );
    assert!(
        coded.stats().frames_sent > coded_at_stop,
        "the compressed wall did not resume when it alone was enabled"
    );
}

#[test]
fn with_no_node_service_the_raw_wall_still_sends_where_it_was_told() {
    // ADR 0022's honest-degradation rule, and the manual path staying
    // first-class: a machine with no Bench running has no NMOS presence,
    // and the wall goes where `--resend20-dest` says regardless. The port
    // here answers nothing at all.
    let dead = free_port();
    let resend20 = resend20::ReSend20::start(&options20(dead, free_port(), true))
        .expect("a raw wall with no node service still starts");
    let sink = resend20.sink();
    assert!(
        resend20.enabled(),
        "with nothing to tell it otherwise, a wall told to send is sending"
    );
    pump(&[sink.as_ref()], 40);
    until("frames to reach the wire with no node in sight", || {
        resend20.stats().frames_sent > 0
    });
}

/// **R-35, on both senders at once: `kill -9` clears them within the lease
/// window.** Ignored by default — it takes about as long as the lease
/// does, which is past this project's 45-second cap on an unattended run,
/// so it is a measurement a person starts:
///
/// ```text
/// cargo test --release -p lunalux-multiview --test resend20_nmos -- \
///     --ignored --nocapture kill_9
/// ```
///
/// MV-02 measured the compressed wall's own figure at 47.7 s through this
/// same client, beside N-03's 43 s and O-03's 46 s. What is new here is
/// not the duration but the **count**: a process holding two registrations
/// is killed, and *both* have to go. One lease covers the attachment, so a
/// sender that outlived it would mean a second attachment nothing was
/// renewing — a ghost a controller could still route to.
#[test]
#[ignore = "takes about a lease (~35s) — past the 45s unattended cap, so a person starts it"]
fn kill_9_clears_both_senders_from_the_node() {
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
            "--resend20",
            "--resend20-dest",
            &format!("127.0.0.1:{}", free_port()),
            "--resend20-size",
            "320x180",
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

    until("both walls to appear in the node's IS-04", || {
        hosted.advertised_sender(CODED).is_some() && hosted.advertised_sender(RAW).is_some()
    });
    eprintln!("both walls are on the node; killing the process with SIGKILL");

    // SIGKILL: no destructor, no deregistration, no goodbye. Exactly what
    // a crash looks like to a host, which is the point of a lease
    // (ADR 0022 §5).
    let killed = Instant::now();
    child.kill().expect("SIGKILL reaches the child");
    let _ = child.wait();

    let deadline = killed + Duration::from_secs(90);
    while hosted.advertised_sender(CODED).is_some() || hosted.advertised_sender(RAW).is_some() {
        assert!(
            Instant::now() < deadline,
            "90 seconds after kill -9 the node still advertises {}{}{} — a controller would show \
             a sender that nothing is behind",
            if hosted.advertised_sender(CODED).is_some() {
                CODED
            } else {
                ""
            },
            if hosted.advertised_sender(CODED).is_some() && hosted.advertised_sender(RAW).is_some()
            {
                " and "
            } else {
                ""
            },
            if hosted.advertised_sender(RAW).is_some() {
                RAW
            } else {
                ""
            },
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let took = killed.elapsed();

    eprintln!(
        "\n  R-35, both walls: kill -9 cleared both senders in {:.1} s \
         (lease {} s, host sweeping every 3 s)\n",
        took.as_secs_f64(),
        lunalux_node_service::DEFAULT_LEASE.as_secs(),
    );
    assert!(
        took <= Duration::from_secs(60),
        "the senders took {:.1} s to come off the node, which is well past a 30 s lease plus a \
         3 s sweep — something is renewing a lease for a process that is gone",
        took.as_secs_f64()
    );
}
