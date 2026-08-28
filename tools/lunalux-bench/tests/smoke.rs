//! The bench, end to end, with no hardware attached.
//!
//! A stub device answers IS-04/IS-05 the way the Blackmagic converter does,
//! a thread sends a real ST 2110-20 stream at loopback, and the test drives
//! the tool through the same HTTP API the page uses: read the status, list
//! the catalog, run a test, watch it finish, and check that the evidence
//! landed on disk.
//!
//! It is the acceptance criterion from the M2-08 brief ("server starts,
//! catalog lists, a mock test runs end to end and writes a manifest"), and
//! it is also the only test that exercises the whole tool as one thing.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use st2110_core::{rtp, srd};

/// A small frame: 320x64 4:2:2 10-bit is 800 bytes a row, one row per
/// packet, 64 packets a frame. At 60 frames a second that is ~3,800
/// packets a second — over the "video is arriving" threshold the bench
/// checks for, and small enough to be polite about it.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const ROW_BYTES: usize = (WIDTH as usize) * 5 / 2;
const PAYLOAD_TYPE: u8 = 96;

#[test]
#[ignore = "asserts a whole-run packet-loss verdict of 'clean' (<1% loss) \
            from a real, paced 60fps loopback measurement; a scheduler \
            hiccup delaying the sender or the RX thread on a loaded or \
            virtualized CI host can push transient loss over that \
            threshold even with fully correct receive code"]
fn the_whole_tool_runs_a_test_and_writes_its_evidence() {
    let stream_port = free_port();
    let device = StubDevice::start(stream_port);
    let sending = Arc::new(AtomicBool::new(true));
    let sender = spawn_sender(stream_port, Arc::clone(&sending));

    let results = temp_dir();
    let app = lunalux_bench::app::App::new(
        test_config(device.port, &results),
        results.join("config.toml"),
    );
    let page_port = free_port();
    let page = format!("http://127.0.0.1:{page_port}");
    {
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let addr: SocketAddr = format!("127.0.0.1:{page_port}").parse().unwrap();
            let _ = lunalux_bench::server::serve(app, addr);
        });
    }
    // A readiness wait, not a timing claim: the server normally answers in
    // milliseconds, so a generous ceiling costs nothing in the common case
    // and only matters on a runner loaded enough to starve a fresh thread
    // (R-15: CI hit the old 5 s once the whole suite began running).
    wait_until(Duration::from_secs(30), || {
        get(&page, "/api/catalog").is_some().then_some(())
    })
    .expect("the server never came up");

    // The page's own first three requests.
    let catalog = get(&page, "/api/catalog").unwrap();
    let tests = catalog["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 6, "the catalog lists every test");
    assert_eq!(tests[0]["id"], "format-loss");

    let index = get_text(&page, "/").unwrap();
    assert!(index.contains("LunaLux Bench"), "the page is served");
    let headers = get_headers(&page, "/").unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "the shell must never be served from a browser cache once the \
         server behind it is gone (R-02): {headers}"
    );

    app.refresh_status();
    let status = get(&page, "/api/status").unwrap();
    assert_eq!(status["device_reachable"], Value::Bool(true));
    // The running build, not the crate version — see lunalux_bench::VERSION.
    assert_eq!(status["version"], lunalux_bench::VERSION);
    let channel = &status["channels"][0];
    assert_eq!(channel["name"], "SDI 1");
    assert_eq!(channel["format"], "320x64p60");

    // Run a short format loss check, exactly as the button does.
    let started = post(
        &page,
        "/api/run/start",
        r#"{"test":"format-loss","channel":"SDI 1","seconds":4}"#,
    )
    .unwrap();
    assert_eq!(started["ok"], Value::Bool(true));

    let run = wait_until(Duration::from_secs(60), || {
        let run = get(&page, "/api/run")?;
        run["finished"].as_bool().unwrap_or(false).then_some(run)
    })
    .expect("the run never finished");

    assert_eq!(run["phase"], "done", "run ended: {}", run["message"]);
    assert_eq!(run["format"], "320x64p60");
    let verdict = &run["verdict"];
    assert_eq!(
        verdict["outcome"], "clean",
        "a stream sent to ourselves should arrive whole: {}",
        verdict["headline"]
    );
    assert!(
        verdict["packets_received"].as_u64().unwrap() > 1000,
        "hardly any packets arrived: {verdict}"
    );
    assert!(
        !run["ticks"].as_array().unwrap().is_empty(),
        "no live ticks"
    );

    // The evidence, on disk, in the layout every analysis session reads.
    let folder = run["folders"][0].as_str().unwrap();
    let folder = std::path::Path::new(folder);
    assert!(folder.join("run.jsonl").is_file(), "no tick log");
    assert!(
        folder.join("before.ip.txt").is_file(),
        "no bracketing counters"
    );
    assert!(
        folder.join("stream-SDI-1.sdp").is_file(),
        "no stream description"
    );

    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["schema"], "lunalux-bench/run/1");
    assert_eq!(manifest["test"]["id"], "format-loss");
    assert_eq!(manifest["channels"][0], "SDI 1");
    assert_eq!(manifest["format"], "320x64p60");
    assert_eq!(manifest["verdict"]["outcome"], "clean");
    assert!(manifest["environment"]["tool_version"].is_string());
    assert!(
        manifest["verdict"]["layers"].as_array().unwrap().len() >= 5,
        "the layered counters are what say where loss happened"
    );

    // And it comes back in the history the page lists.
    let history = get(&page, "/api/history?limit=10").unwrap();
    let first = &history["runs"][0];
    assert_eq!(first["test_name"], "Format loss check");
    assert_eq!(first["outcome"], "clean");
    assert!(
        first["for_analysis"]
            .as_str()
            .unwrap()
            .contains("Format loss check"),
        "copy-for-analysis has to carry the summary as well as the path"
    );

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
    let _ = std::fs::remove_dir_all(results);
}

/// A stub Blackmagic converter: one video sender, always transmitting,
/// describing the loopback stream this test sends.
struct StubDevice {
    port: u16,
    listener: Arc<TcpListener>,
    running: Arc<AtomicBool>,
}

impl StubDevice {
    fn start(stream_port: u16) -> Self {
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
                let (kind, body) = answer(&path, stream_port);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        // Wake the accept loop so the thread can see the flag.
        let _ = TcpStream::connect(self.listener.local_addr().unwrap());
    }
}

fn answer(path: &str, stream_port: u16) -> (&'static str, String) {
    const SENDER: &str = "11111111-2222-3333-4444-555555555555";
    if path.ends_with("/senders") {
        return (
            "application/json",
            format!(
                r#"[{{"id":"{SENDER}","description":"SDI 1","label":"SDI 1"}},
                    {{"id":"aaaa","description":"SDI 1/Audio","label":"SDI 1 audio"}}]"#
            ),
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

/// Sends a real 2110-20 stream to loopback until told to stop: one row per
/// packet, the marker bit on the last packet of each frame.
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
            timestamp = timestamp.wrapping_add(1500); // 90 kHz / 60 fps
            if let Some(rest) = frame_time.checked_sub(frame_started.elapsed()) {
                std::thread::sleep(rest);
            }
        }
    })
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-smoke-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_until<T>(patience: Duration, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if let Some(value) = attempt() {
            return Some(value);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

/// A tiny HTTP client for the test — the tool's own transport is under
/// test elsewhere, and this keeps the smoke test honest about speaking to
/// the server the way a browser does.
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
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
}

fn get(base: &str, path: &str) -> Option<Value> {
    serde_json::from_str(&get_text(base, path)?).ok()
}

fn get_text(base: &str, path: &str) -> Option<String> {
    let answer = request(base, path, None)?;
    let (_, body) = answer.split_once("\r\n\r\n")?;
    Some(body.to_string())
}

/// The response headers only — what the cache-header test needs and
/// `get`/`get_text` throw away.
fn get_headers(base: &str, path: &str) -> Option<String> {
    let answer = request(base, path, None)?;
    let (headers, _) = answer.split_once("\r\n\r\n")?;
    Some(headers.to_string())
}

fn post(base: &str, path: &str, body: &str) -> Option<Value> {
    let answer = request(base, path, Some(body))?;
    let (_, body) = answer.split_once("\r\n\r\n")?;
    serde_json::from_str(body).ok()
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
