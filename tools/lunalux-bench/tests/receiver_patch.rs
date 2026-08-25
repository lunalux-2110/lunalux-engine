//! The owner's actual path: patching the box's receiver from the browser
//! panel, not curl (M4-06). The API is known-good (M4-05); this drives the
//! same HTTP surface the page uses, against a stub receiver device, to find
//! and then close the gap the owner hit: patching before (or after)
//! `lunalux-pattern` is actually sending leaves the box pointed at a dead
//! group with nothing in the UI saying so.
//!
//! Every scenario here is a refusal or a confirmation the panel must show
//! in one sentence: a missing SDP file, an SDP that does not parse, a
//! destination nothing is sending to, and — the happy path — a patch that
//! succeeds and says exactly what the box resolved to.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

const RECEIVER_ID: &str = "99999999-8888-7777-6666-555555555555";

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-receiver-patch-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// What the stub device currently believes about its one receiver — set by
/// a `staged` PATCH, read back by `active`, exactly the round trip
/// `App::patch_receiver`'s confirmation step depends on.
#[derive(Default)]
struct ReceiverState {
    enabled: bool,
    destination: Option<(String, u16)>,
}

/// A stub Blackmagic converter with one video receiver — no senders, since
/// nothing here patches or measures one.
struct ReceiverDevice {
    port: u16,
    listener: Arc<TcpListener>,
    running: Arc<AtomicBool>,
    state: Arc<Mutex<ReceiverState>>,
}

impl ReceiverDevice {
    fn start() -> Self {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").unwrap());
        let port = listener.local_addr().unwrap().port();
        let running = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new(ReceiverState::default()));
        let thread_listener = Arc::clone(&listener);
        let thread_running = Arc::clone(&running);
        let thread_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in thread_listener.incoming() {
                if !thread_running.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let mut lines = request.split("\r\n");
                let first_line = lines.next().unwrap_or_default().to_string();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
                let (kind, response_body) = answer(&method, &path, body, &thread_state);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{response_body}",
                        response_body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self {
            port,
            listener,
            running,
            state,
        }
    }

    fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.listener.local_addr().unwrap());
    }
}

fn answer(
    method: &str,
    path: &str,
    body: &str,
    state: &Arc<Mutex<ReceiverState>>,
) -> (&'static str, String) {
    if path.ends_with("/receivers") {
        return (
            "application/json",
            format!(r#"[{{"id":"{RECEIVER_ID}","description":"SDI 1","label":"SDI 1"}}]"#),
        );
    }
    if method == "PATCH" && path.contains("/receivers/") && path.ends_with("/staged") {
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let mut guard = state.lock().unwrap();
        if let Some(enable) = parsed.get("master_enable").and_then(Value::as_bool) {
            guard.enabled = enable;
        }
        if let Some(sdp) = parsed
            .get("transport_file")
            .and_then(|t| t.get("data"))
            .and_then(Value::as_str)
        {
            if let Ok(outcome) = lunalux_sdp::parse(sdp) {
                if let Some(dest) = lunalux_nmos::StreamFormat::from_sdp(sdp, &outcome.description)
                    .and_then(|f| f.destination)
                {
                    guard.destination = Some((dest.ip, dest.port));
                }
            }
        }
        return ("application/json", "{}".to_string());
    }
    if path.contains("/receivers/") && (path.ends_with("/active") || path.ends_with("/staged")) {
        let guard = state.lock().unwrap();
        let (ip, port) = guard
            .destination
            .clone()
            .map(|(ip, port)| (ip, port.to_string()))
            .unwrap_or_else(|| ("null".to_string(), "\"auto\"".to_string()));
        let ip_json = if ip == "null" {
            "null".to_string()
        } else {
            format!("\"{ip}\"")
        };
        return (
            "application/json",
            format!(
                r#"{{"master_enable":{},"transport_params":[
                    {{"multicast_ip":{ip_json},"destination_port":{port}}}]}}"#,
                guard.enabled
            ),
        );
    }
    ("application/json", "{}".to_string())
}

/// A bare UDP source blasting datagrams at `dest` — enough to exercise the
/// "is anything on the wire" check, deliberately not a real RTP stream: the
/// check this test proves only ever counts datagrams.
fn spawn_udp_blast(dest: SocketAddr, sending: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a sending socket");
        while sending.load(Ordering::Relaxed) {
            let _ = socket.send_to(&[0u8; 256], dest);
            std::thread::sleep(Duration::from_micros(200));
        }
    })
}

fn sdp_for(ip: &str, port: u16) -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 {ip}\r\ns=lunalux-pattern\r\nt=0 0\r\n\
         m=video {port} RTP/AVP 96\r\nc=IN IP4 {ip}\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=320; height=64; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
         TP=2110TPN;\r\na=mediaclk:direct=0\r\n"
    )
}

fn serve(app: &Arc<lunalux_bench::app::App>) -> String {
    let page_port = free_port();
    let page = format!("http://127.0.0.1:{page_port}");
    let app = Arc::clone(app);
    std::thread::spawn(move || {
        let addr: SocketAddr = format!("127.0.0.1:{page_port}").parse().unwrap();
        let _ = lunalux_bench::server::serve(app, addr);
    });
    wait_until(Duration::from_secs(5), || {
        get(&page, "/api/catalog").map(|_| ())
    })
    .expect("the server never came up");
    page
}

fn wait_until<T>(patience: Duration, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    while Instant::now() < deadline {
        if let Some(value) = attempt() {
            return Some(value);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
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

fn start_app(device: &ReceiverDevice) -> Arc<lunalux_bench::app::App> {
    let results = temp_dir("results");
    lunalux_bench::app::App::new(
        test_config(device.port, &results),
        results.join("config.toml"),
    )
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
    config.network.interface = Some("lo0".into());
    config.bench.results = results.to_path_buf();
    config
}

#[test]
fn patching_a_missing_sdp_file_is_refused_in_one_sentence() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve(&app);

    let answer = post(
        &page,
        "/api/receiver",
        r#"{"channel":"SDI 1","sdp_path":"/nonexistent/pattern.sdp","on":true}"#,
    )
    .unwrap();
    let error = answer["error"].as_str().expect("no error reported");
    assert!(
        error.contains("/nonexistent/pattern.sdp"),
        "the refusal should name the file: {error}"
    );

    device.stop();
}

#[test]
fn patching_an_sdp_file_that_does_not_parse_is_refused_in_one_sentence() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve(&app);
    let dir = temp_dir("garbage-sdp");
    let sdp_path = dir.join("garbage.sdp");
    std::fs::write(&sdp_path, "this is not an SDP file at all").unwrap();

    let answer = post(
        &page,
        "/api/receiver",
        &format!(
            r#"{{"channel":"SDI 1","sdp_path":"{}","on":true}}"#,
            sdp_path.display()
        ),
    )
    .unwrap();
    let error = answer["error"].as_str().expect("no error reported");
    assert!(
        error.to_lowercase().contains("sdp") || error.to_lowercase().contains("parse"),
        "the refusal should say the file is not usable: {error}"
    );

    device.stop();
}

/// The owner's actual bug: patching a receiver at a group nobody is
/// sending to must be refused, not silently accepted — the sender was not
/// started yet, or its `--duration` already expired, and the box would
/// otherwise be pointed at a dead group with nothing saying so.
#[test]
fn patching_a_destination_nothing_is_sending_to_is_refused_by_name() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve(&app);
    let dir = temp_dir("dead-group");
    let port = free_port();
    let sdp_path = dir.join("pattern.sdp");
    std::fs::write(&sdp_path, sdp_for("127.0.0.1", port)).unwrap();

    // Nothing is sending to 127.0.0.1:<port> — the sender never started.
    let answer = post(
        &page,
        "/api/receiver",
        &format!(
            r#"{{"channel":"SDI 1","sdp_path":"{}","on":true}}"#,
            sdp_path.display()
        ),
    )
    .unwrap();
    let error = answer["error"].as_str().expect("no error reported");
    assert!(
        error.contains(&format!("127.0.0.1:{port}")),
        "the refusal should name the destination checked: {error}"
    );
    assert!(
        error.contains("lunalux-pattern"),
        "the house style names the likely culprit: {error}"
    );

    // The device must never have been told to enable the receiver: the
    // whole point of the check is to refuse before that PATCH is sent.
    assert!(
        !device.state.lock().unwrap().enabled,
        "the box should never have been told to receive a dead group"
    );

    device.stop();
}

/// The happy path: a real stream is on the wire, the patch succeeds, and
/// the panel is told exactly what the box resolved to — not a silent
/// success.
#[test]
fn a_successful_patch_says_what_the_receiver_resolved_to() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve(&app);
    let dir = temp_dir("live-group");
    let port = free_port();
    let sdp_path = dir.join("pattern.sdp");
    std::fs::write(&sdp_path, sdp_for("127.0.0.1", port)).unwrap();

    let sending = Arc::new(AtomicBool::new(true));
    let dest: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let sender = spawn_udp_blast(dest, Arc::clone(&sending));
    // Give the blast a moment's head start so the very first sample window
    // is not itself the reason nothing was seen yet.
    std::thread::sleep(Duration::from_millis(100));

    let answer = post(
        &page,
        "/api/receiver",
        &format!(
            r#"{{"channel":"SDI 1","sdp_path":"{}","on":true}}"#,
            sdp_path.display()
        ),
    )
    .unwrap();
    assert_eq!(answer["ok"], Value::Bool(true), "{answer}");
    let message = answer["message"].as_str().expect("no confirmation message");
    assert!(
        message.contains("SDI 1") && message.contains(&format!("127.0.0.1:{port}")),
        "the confirmation should say what it resolved to: {message}"
    );

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
}

#[test]
fn disconnecting_confirms_the_device_stopped_receiving() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve(&app);
    let dir = temp_dir("disconnect");
    let port = free_port();
    let sdp_path = dir.join("pattern.sdp");
    std::fs::write(&sdp_path, sdp_for("127.0.0.1", port)).unwrap();

    let sending = Arc::new(AtomicBool::new(true));
    let dest: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let sender = spawn_udp_blast(dest, Arc::clone(&sending));
    std::thread::sleep(Duration::from_millis(100));

    let patched = post(
        &page,
        "/api/receiver",
        &format!(
            r#"{{"channel":"SDI 1","sdp_path":"{}","on":true}}"#,
            sdp_path.display()
        ),
    )
    .unwrap();
    assert_eq!(patched["ok"], Value::Bool(true), "{patched}");

    let answer = post(&page, "/api/receiver", r#"{"channel":"SDI 1","on":false}"#).unwrap();
    assert_eq!(answer["ok"], Value::Bool(true), "{answer}");
    let message = answer["message"].as_str().expect("no confirmation message");
    assert!(
        message.contains("SDI 1") && message.to_lowercase().contains("disconnect"),
        "the confirmation should say the device is no longer receiving: {message}"
    );

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
}
