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

#![cfg(target_os = "macos")]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

// The tool's own module, compiled into this test binary. A binary crate
// has no library target to depend on, and copying the module would be
// testing a copy — so it is included, and the parts the *tool* uses but a
// control test does not are allowed to look unused here.
#[path = "../src/resend.rs"]
#[allow(dead_code)]
mod resend;

/// Small: this test is about control, and an identity codec emits the
/// whole planar frame. 160x90 is 86 400 bytes a frame, which a loopback
/// socket carries without the pool sizing becoming the subject.
const WIDTH: u32 = 160;
const HEIGHT: u32 = 90;

fn free_port() -> u16 {
    let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    port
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
        label: "multiview.PGM".to_string(),
        no_nmos: false,
        node_service_port: port,
        start_enabled: enabled,
    }
}

/// A host: a node, the registration service, and enough HTTP to reach them.
struct Hosted {
    port: u16,
    service: Arc<Service>,
}

impl Hosted {
    fn start() -> Hosted {
        let node = Arc::new(Node::new(NodeConfig::default(), Identity::in_memory()));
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
        let body = self
            .node()
            .respond("GET", "/x-nmos/node/v1.3/senders", None)
            .response
            .body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|sender| sender["label"] == label)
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
        hosted.advertised_sender("multiview.PGM").is_some()
    });
    let advertised = hosted
        .advertised_sender("multiview.PGM")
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
        hosted.advertised_sender("multiview.PGM").is_none()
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
