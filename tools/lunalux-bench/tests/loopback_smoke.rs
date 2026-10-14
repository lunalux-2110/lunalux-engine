//! The loopback check end to end, with **no device stub at all** (R-18):
//! `App` is started with an empty `device.address`, exactly what a fresh
//! install has, and the catalog's one device-free entry is driven through
//! the same HTTP API the page uses — start it, watch it open a viewer,
//! finish, and write the same evidence any other run writes.
//!
//! Both binaries the run touches — `lunalux-pattern` (the signal it sends
//! itself) and `viewer-dev` (the picture it opens) — are stood in for by a
//! fake [`lunalux_bench::launcher::ProcessLauncher`], the same seam
//! `tests/demo_smoke.rs` and `tests/watch_smoke.rs` each drive for one of
//! the two; this test needs both at once, since a loopback run starts its
//! own sender *and* always opens a window.
//!
//! The fake sender puts real ST 2110-20 packets on the wire so the
//! measurement actually receives something, sent in a tight loop rather
//! than paced to 60fps — R-09's lesson from `tests/demo_smoke.rs`: a fixed
//! per-packet sleep is not reliable on a shared, virtualized CI host, and
//! this test only needs *some* video to have arrived, never a precise loss
//! figure (that assertion is what the project's other loopback smoke tests
//! mark `#[ignore]` for).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use st2110_core::{rtp, srd};

use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

mod support;
use support::{free_port, serve_for_test, wait_until};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const ROW_BYTES: usize = (WIDTH as usize) * 5 / 2;
const PAYLOAD_TYPE: u8 = 96;

/// Stands in for a real PNG: small, ASCII, and enough to prove the bytes
/// `viewer-dev --snapshot` would have written are the bytes the browser
/// gets back.
const FAKE_SNAPSHOT: &[u8] = b"not a real png -- just a marker for the test";

/// Stands in for both binaries a loopback run touches: writes the SDP
/// `--sdp-out` names and sends real packets to `--dest` for
/// [`Binary::Pattern`], and drops a fake snapshot where `--snapshot` would
/// have written a real one for [`Binary::Viewer`].
struct FakeLauncher {
    pattern_spawned: Arc<AtomicUsize>,
    viewer_spawned: Arc<AtomicUsize>,
}

struct FakeProcess {
    sending: Option<Arc<AtomicBool>>,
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
        if let Some(sending) = &self.sending {
            sending.store(false, Ordering::Relaxed);
        }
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
        match binary {
            Binary::Pattern => {
                self.pattern_spawned.fetch_add(1, Ordering::Relaxed);
                let sdp_out = arg_value(args, "--sdp-out").expect("no --sdp-out in the args");
                let dest = arg_value(args, "--dest").expect("no --dest in the args");
                let addr: SocketAddr = dest.parse().expect("a real address:port");
                std::fs::write(sdp_out, sdp_for(&addr.ip().to_string(), addr.port())).unwrap();
                let SocketAddr::V4(addr) = addr else {
                    panic!("the loopback check only ever sends to an IPv4 destination")
                };

                let sending = Arc::new(AtomicBool::new(true));
                spawn_sender(addr, Arc::clone(&sending));
                Ok(Box::new(FakeProcess {
                    sending: Some(sending),
                    killed: false,
                }))
            }
            // Only a headless engine starts walls (MV-14); this one is not.
            Binary::Multiview => Err("this smoke test starts no wall".to_string()),
            Binary::Viewer => {
                self.viewer_spawned.fetch_add(1, Ordering::Relaxed);
                if let Some(snapshot) = arg_value(args, "--snapshot") {
                    let _ = std::fs::write(snapshot, FAKE_SNAPSHOT);
                }
                Ok(Box::new(FakeProcess {
                    sending: None,
                    killed: false,
                }))
            }
        }
    }
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// A working ST 2110-20 transport file for a `WIDTH`x`HEIGHT`@60 stream —
/// the same shape `StreamFormat::from_sdp` needs to read a format back out
/// of, at the destination the run actually asked for.
fn sdp_for(ip: &str, port: u16) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 {ip}\r\ns=lunalux-pattern\r\nt=0 0\r\n\
         m=video {port} RTP/AVP {PAYLOAD_TYPE}\r\nc=IN IP4 {ip}\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; height={HEIGHT}; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
         TP=2110TPN;\r\na=mediaclk:direct=0\r\n"
    )
}

/// Sends real RTP/SRD frames to `dest` in a tight loop until `sending` is
/// cleared — deliberately unpaced (R-09): this test only needs the
/// measurement to see *some* video, never a specific loss figure, and a
/// fixed per-packet sleep is what made this style of test flaky on a
/// shared runner before `tests/demo_smoke.rs` dropped it.
fn spawn_sender(dest: std::net::SocketAddrV4, sending: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a sending socket");
        let row = vec![0x55u8; ROW_BYTES];
        let mut packet = [0u8; 2048];
        let mut sequence: u32 = 0;
        let mut timestamp: u32 = 0;
        while sending.load(Ordering::Relaxed) {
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
                let _ = socket.send_to(&packet[..len], dest);
                sequence = sequence.wrapping_add(1);
                if !sending.load(Ordering::Relaxed) {
                    return;
                }
            }
            timestamp = timestamp.wrapping_add(1500);
        }
    });
}

/// This machine's settings, with **no device address and no interface at
/// all** — the exact shape of a fresh install's config, which is the whole
/// point of R-18, re-verified the hard way for R-20: the check used to
/// pass only because this function set the interface to loopback by hand,
/// exactly the manual step the owner had to discover on a real bench
/// ("note i had to choose lo0 loopback to make that work"). The check now
/// finds this machine's loopback interface itself, so nothing is set here.
///
/// The send range is a single unicast "group" on loopback, the same choice
/// `tests/demo_smoke.rs` makes and explains: a real multicast join is not
/// what this test is proving, and unicast datagrams count in
/// `arrival::sample` exactly the same way.
fn test_config(results: &std::path::Path) -> lunalux_config::Config {
    let mut config = lunalux_config::Config::default();
    config.bench.results = results.to_path_buf();
    config.send.groups = lunalux_config::MulticastRange {
        first_group: std::net::Ipv4Addr::new(127, 0, 0, 1),
        last_group: std::net::Ipv4Addr::new(127, 0, 0, 1),
        port: free_port(),
    };
    config
}

const TEST_ARRIVAL_BUDGET: lunalux_bench::demo::ArrivalBudget =
    lunalux_bench::demo::ArrivalBudget {
        sample: Duration::from_millis(500),
        attempts: 10,
    };

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-loopback-smoke-{name}-{}-{:?}",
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

#[test]
fn the_loopback_check_runs_and_opens_a_window_with_no_device_configured_at_all() {
    let results = temp_dir("run");
    let pattern_spawned = Arc::new(AtomicUsize::new(0));
    let viewer_spawned = Arc::new(AtomicUsize::new(0));
    let launcher = Arc::new(FakeLauncher {
        pattern_spawned: Arc::clone(&pattern_spawned),
        viewer_spawned: Arc::clone(&viewer_spawned),
    });

    let app = lunalux_bench::app::App::new_with_launcher_and_arrival_budgets(
        test_config(&results),
        results.join("config.toml"),
        launcher,
        lunalux_bench::demo::ArrivalBudget::default(),
        TEST_ARRIVAL_BUDGET,
    );
    let page = serve_for_test(&app);

    // The whole point of R-18: a fresh machine with no device.address still
    // sees this test in the list. UI-09: and the status says nothing about
    // the device it does not have — no headline, no advice — only what
    // this machine is sending on and receiving on.
    let status = get(&page, "/api/v1/status").unwrap();
    assert_eq!(status["device_configured"], Value::Bool(false));
    assert_eq!(status["headline"], "", "{status}");
    assert_eq!(status["advice"], Value::Null, "{status}");
    assert!(status["groups"]["sending"].is_array(), "{status}");
    assert!(status["groups"]["receiving"].is_array(), "{status}");

    let catalog = get(&page, "/api/v1/catalog").unwrap();
    let tests = catalog["tests"].as_array().unwrap();
    let loopback = tests
        .iter()
        .find(|t| t["id"] == "loopback")
        .expect("the loopback check must be in the catalog");
    assert_eq!(loopback["requires_device"], Value::Bool(false));
    assert_eq!(loopback["watch"], "always");

    let started = post(
        &page,
        "/api/v1/run/start",
        r#"{"test":"loopback","seconds":3}"#,
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true), "{started}");

    let run = wait_until(Duration::from_secs(30), || {
        let run = get(&page, "/api/v1/run")?;
        run["finished"].as_bool().unwrap_or(false).then_some(run)
    })
    .expect("the loopback check never finished");

    assert_eq!(run["phase"], "done", "run ended: {}", run["message"]);
    assert_eq!(run["channels"], serde_json::json!(["This machine"]));
    // R-20: a run that proves this machine can send also hands the operator
    // the SDP a receiver needs, on the page, not only in the run folder.
    let sdp = run["sdp"].as_str().expect("the run carries its own SDP");
    assert!(sdp.starts_with("v=0"), "{sdp}");
    assert_ne!(
        run["verdict"]["outcome"], "failed",
        "nothing arrived at all: {}",
        run["verdict"]["headline"]
    );

    // It opened a picture (R-18's second requirement), not just counters.
    assert_eq!(
        pattern_spawned.load(Ordering::Relaxed),
        1,
        "exactly one sender for one run"
    );
    assert_eq!(
        viewer_spawned.load(Ordering::Relaxed),
        1,
        "a loopback check always opens a viewer"
    );
    let snapshot_url = run["snapshot_url"]
        .as_str()
        .expect("no snapshot on the run");
    assert_eq!(get_bytes(&page, snapshot_url), FAKE_SNAPSHOT);

    // The same evidence any other run writes (R-18's third requirement):
    // the manifest, the tick log, and the stream's own SDP, all in the same
    // run folder.
    let folder = run["folders"][0].as_str().unwrap();
    let folder = std::path::Path::new(folder);
    assert!(folder.join("run.jsonl").is_file(), "no tick log");
    assert!(
        folder.join("stream-This-machine.sdp").is_file(),
        "no stream description"
    );
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["test"]["id"], "loopback");
    assert_eq!(manifest["channels"][0], "This machine");

    // And it shows up in history exactly like any other test.
    let history = get(&page, "/api/v1/history?limit=5").unwrap();
    let entry = &history["runs"][0];
    assert_eq!(entry["test_name"], "Loopback check");
    assert_eq!(
        entry["snapshot_url"].as_str().unwrap(),
        snapshot_url,
        "the run view and history must point at the same evidence"
    );

    let _ = std::fs::remove_dir_all(&results);
}
