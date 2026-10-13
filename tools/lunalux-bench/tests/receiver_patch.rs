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
//!
//! R-03 adds the same surface for a *pasted* SDP, which is how an operator
//! who was handed one in an email gets it into the bench at all: the text
//! is described before anything is sent to the box, a malformed or
//! audio-only paste is refused with a sentence naming the problem, and a
//! stream that is understood can be kept by name so its second use is a
//! click.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

mod support;
use support::{free_port, serve_for_test};

const RECEIVER_ID: &str = "99999999-8888-7777-6666-555555555555";
/// The device that receiver belongs to. Since M6-05 a controller reads a
/// device's `controls` to learn where its connection API is, so a fake
/// device that publishes none is one nothing can be patched onto.
const DEVICE_ID: &str = "11111111-2222-3333-4444-555555555555";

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
                let (kind, response_body) = answer(&method, &path, body, port, &thread_state);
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
    port: u16,
    state: &Arc<Mutex<ReceiverState>>,
) -> (&'static str, String) {
    if path.ends_with("/devices") {
        return (
            "application/json",
            format!(
                r#"[{{"id":"{DEVICE_ID}","label":"SDI","controls":[
                    {{"type":"urn:x-nmos:control:sr-ctrl/v1.1",
                      "href":"http://127.0.0.1:{port}/x-nmos/connection/v1.1",
                      "authorization":false}}]}}]"#
            ),
        );
    }
    if path.ends_with("/receivers") {
        return (
            "application/json",
            format!(
                r#"[{{"id":"{RECEIVER_ID}","description":"SDI 1","label":"SDI 1",
                     "device_id":"{DEVICE_ID}"}}]"#
            ),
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
///
/// No sleep between sends, deliberately (R-09): `arrival::sample`'s own
/// `unicast_traffic_is_counted_without_a_join` test uses this same
/// tight-loop shape and is reliable on every runner this project uses,
/// including GitHub's shared macOS ones. This loop used to
/// `sleep(200µs)` between sends, a duration far below what a virtualized
/// scheduler's timer resolution can reliably honor — on a real
/// GitHub-hosted macOS runner that rounded up to something coarse enough
/// to push the achieved rate under `arrival::ARRIVING_THRESHOLD`, the
/// exact bug R-09 found and fixed in `tests/demo_smoke.rs`'s identical
/// pattern.
fn spawn_udp_blast(dest: SocketAddr, sending: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a sending socket");
        while sending.load(Ordering::Relaxed) {
            let _ = socket.send_to(&[0u8; 256], dest);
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
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.to_path_buf();
    // Saved streams go inside this test's own directory for the same
    // reason the settings file does: nothing here may read or write the
    // developer's real LunaLux folder.
    config.streams.directory = results.join("streams");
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

#[test]
fn patching_a_missing_sdp_file_is_refused_in_one_sentence() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let answer = post(
        &page,
        "/api/v1/receiver",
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
    let page = serve_for_test(&app);
    let dir = temp_dir("garbage-sdp");
    let sdp_path = dir.join("garbage.sdp");
    std::fs::write(&sdp_path, "this is not an SDP file at all").unwrap();

    let answer = post(
        &page,
        "/api/v1/receiver",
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
    let page = serve_for_test(&app);
    let dir = temp_dir("dead-group");
    let port = free_port();
    let sdp_path = dir.join("pattern.sdp");
    std::fs::write(&sdp_path, sdp_for("127.0.0.1", port)).unwrap();

    // Nothing is sending to 127.0.0.1:<port> — the sender never started.
    let answer = post(
        &page,
        "/api/v1/receiver",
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
        error.contains("still running"),
        "the house style names the likely culprit: {error}"
    );
    // R-20: the refusal also says what this machine listened *on* — the one
    // real failure of this check was a sender pointed at a different
    // interface, which "nothing is arriving" alone cannot distinguish.
    assert!(
        error.contains("the interface the video is on"),
        "the refusal should question the interface, not only the sender: {error}"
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
    let page = serve_for_test(&app);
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
        "/api/v1/receiver",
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
    let page = serve_for_test(&app);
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
        "/api/v1/receiver",
        &format!(
            r#"{{"channel":"SDI 1","sdp_path":"{}","on":true}}"#,
            sdp_path.display()
        ),
    )
    .unwrap();
    assert_eq!(patched["ok"], Value::Bool(true), "{patched}");

    let answer = post(
        &page,
        "/api/v1/receiver",
        r#"{"channel":"SDI 1","on":false}"#,
    )
    .unwrap();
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

// ---------------------------------------------------- R-03: pasted SDP

/// The bench converter's own transport file, byte for byte from
/// `fixtures/bmd_1080p60_colorbars.sdp`. This is the acceptance criterion:
/// "paste a real SDP from the Blackmagic box into the bench, see it
/// correctly described before anything is patched".
const BLACKMAGIC_SDP: &str = "v=0\r\n    o=- 888783702 2 IN IP4 10.0.0.2\r\n    s=SDI 1\r\n    t=0 0\r\n    m=video 5004 RTP/AVP 96\r\n    c=IN IP4 239.10.10.1/255\r\n    a=source-filter:incl IN IP4 239.10.10.1 10.0.0.2\r\n    a=rtpmap:96 raw/90000\r\n    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080;     exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n    a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r\n    a=mediaclk:direct=0\r\n    a=ssrc:3968947689 cname:12B61A0962BB4C8D840F78197602A378\r\n";

/// One SDI channel's audio, which is what a device publishes alongside the
/// video and exactly the wrong transport file to patch a video receiver
/// onto.
const AUDIO_ONLY_SDP: &str = "v=0\r\n    o=- 888783702 2 IN IP4 10.0.0.2\r\n    s=SDI 1/Audio\r\n    t=0 0\r\n    m=audio 5004 RTP/AVP 97\r\n    c=IN IP4 239.10.10.5/255\r\n    a=rtpmap:97 L24/48000/8\r\n    a=ptime:1\r\n";

/// Turns an SDP into a JSON string body, so a `\r\n`-carrying transport
/// file survives the trip to the server the way the browser sends it.
fn json_body(fields: &[(&str, &str)]) -> String {
    let mut object = serde_json::Map::new();
    for (key, value) in fields {
        object.insert((*key).to_string(), Value::String((*value).to_string()));
    }
    Value::Object(object).to_string()
}

#[test]
fn a_pasted_blackmagic_sdp_is_described_before_anything_is_patched() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let answer = post(
        &page,
        "/api/v1/sdp/describe",
        &json_body(&[("sdp", BLACKMAGIC_SDP)]),
    )
    .unwrap();
    assert!(answer.get("error").is_none(), "{answer}");
    assert_eq!(answer["group"], "239.10.10.1");
    assert_eq!(answer["port"], 5004);
    assert_eq!(answer["label"], "1920x1080p60");
    assert_eq!(answer["frame_rate"], "60");
    assert_eq!(answer["session_name"], "SDI 1");
    let clock = answer["clock"].as_str().expect("a clock line");
    assert!(clock.contains("7C-2E-0D-FF-FE-1B-A4-74"), "{clock}");
    // And nothing was sent to the box to find any of that out.
    assert!(
        !device.state.lock().unwrap().enabled,
        "describing an SDP must never touch the device"
    );

    device.stop();
}

/// The acceptance criterion, first half: "a malformed SDP … refuses with a
/// sentence naming the problem".
#[test]
fn a_malformed_paste_is_refused_with_a_sentence_naming_the_problem() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let answer = post(
        &page,
        "/api/v1/sdp/describe",
        &json_body(&[("sdp", "Hi — here's the stream you asked for. Cheers, Sam")]),
    )
    .unwrap();
    let error = answer["error"].as_str().expect("no refusal");
    assert!(
        error.contains("does not read as an SDP file"),
        "the refusal has to name the problem: {error}"
    );

    device.stop();
}

/// The acceptance criterion, second half: "a valid-but-audio-only SDP …
/// refuses with a sentence naming the problem". It parses perfectly well —
/// which is exactly why "does not parse" would be the wrong answer.
#[test]
fn a_valid_but_audio_only_paste_is_refused_by_saying_it_is_audio() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let answer = post(
        &page,
        "/api/v1/sdp/describe",
        &json_body(&[("sdp", AUDIO_ONLY_SDP)]),
    )
    .unwrap();
    let error = answer["error"].as_str().expect("no refusal");
    assert!(
        error.contains("audio"),
        "the refusal has to say what it actually is: {error}"
    );

    // And patching onto it is refused the same way, before the device is
    // told anything.
    let patched = post(
        &page,
        "/api/v1/receiver",
        &json_body(&[("channel", "SDI 1"), ("sdp", AUDIO_ONLY_SDP)]),
    )
    .unwrap();
    assert!(
        patched["error"]
            .as_str()
            .unwrap_or_default()
            .contains("audio"),
        "{patched}"
    );
    assert!(
        !device.state.lock().unwrap().enabled,
        "the box should never have been patched onto an audio transport file"
    );

    device.stop();
}

/// The whole point of the panel: paste, be told what it is, and receive it
/// — with no file on disk anywhere in the story.
#[test]
fn a_pasted_sdp_can_be_patched_without_ever_writing_a_file() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);
    let port = free_port();
    let sdp = sdp_for("127.0.0.1", port);

    let sending = Arc::new(AtomicBool::new(true));
    let dest: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let sender = spawn_udp_blast(dest, Arc::clone(&sending));
    std::thread::sleep(Duration::from_millis(100));

    let answer = post(
        &page,
        "/api/v1/receiver",
        &json_body(&[("channel", "SDI 1"), ("sdp", &sdp)]),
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

/// Saved streams: the manual-mode stand-in for a registry. Once understood,
/// a stream is kept by name, comes back described, and can be patched by
/// name alone.
#[test]
fn a_stream_saved_by_name_comes_back_described_and_can_be_patched_by_name() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);
    let port = free_port();
    let sdp = sdp_for("127.0.0.1", port);

    // Nothing saved yet, and the panel says where they would go.
    let listed = get(&page, "/api/v1/streams").unwrap();
    assert_eq!(listed["streams"].as_array().unwrap().len(), 0);
    assert!(!listed["directory"].as_str().unwrap_or_default().is_empty());

    let saved = post(
        &page,
        "/api/v1/streams/save",
        &json_body(&[("name", "Camera 1"), ("sdp", &sdp)]),
    )
    .unwrap();
    assert_eq!(saved["ok"], Value::Bool(true), "{saved}");
    assert!(
        saved["message"].as_str().unwrap().contains("Camera 1"),
        "{saved}"
    );

    // It comes back with what LunaLux understands it to be, not just a
    // name — a name alone is not enough to pick from a list.
    let listed = get(&page, "/api/v1/streams").unwrap();
    let streams = listed["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0]["name"], "Camera 1");
    assert_eq!(streams[0]["understood"]["group"], "127.0.0.1");
    assert_eq!(streams[0]["understood"]["port"], port);

    // And the second use is one call naming the stream, no SDP in hand.
    let sending = Arc::new(AtomicBool::new(true));
    let dest: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let sender = spawn_udp_blast(dest, Arc::clone(&sending));
    std::thread::sleep(Duration::from_millis(100));

    let patched = post(
        &page,
        "/api/v1/receiver",
        &json_body(&[("channel", "SDI 1"), ("stream", "Camera 1")]),
    )
    .unwrap();
    assert_eq!(patched["ok"], Value::Bool(true), "{patched}");

    // Forgetting it takes it out of the list.
    let forgotten = post(
        &page,
        "/api/v1/streams/forget",
        &json_body(&[("name", "Camera 1")]),
    )
    .unwrap();
    assert_eq!(forgotten["ok"], Value::Bool(true), "{forgotten}");
    let listed = get(&page, "/api/v1/streams").unwrap();
    assert_eq!(listed["streams"].as_array().unwrap().len(), 0);

    sending.store(false, Ordering::Relaxed);
    let _ = sender.join();
    device.stop();
}

/// A name is only ever saved for text that is a stream — otherwise a name
/// in the list would stand for something that cannot be received, and the
/// operator would find out at the rack.
#[test]
fn text_that_is_not_a_stream_is_never_saved_under_a_name() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let refused = post(
        &page,
        "/api/v1/streams/save",
        &json_body(&[("name", "Camera 1"), ("sdp", "not an SDP")]),
    )
    .unwrap();
    assert!(refused["error"].is_string(), "{refused}");
    assert_eq!(
        get(&page, "/api/v1/streams").unwrap()["streams"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "a name must not survive text that is not a stream"
    );

    device.stop();
}

/// R-03's fourth task: the bench says which source its values came from,
/// rather than leaving an operator to assume the registry that is not
/// there.
#[test]
fn the_bench_says_it_is_working_from_manual_settings() {
    let device = ReceiverDevice::start();
    let app = start_app(&device);
    let page = serve_for_test(&app);

    let settings = get(&page, "/api/v1/settings").unwrap();
    assert_eq!(settings["mode"]["name"], "Manual");
    let explanation = settings["mode"]["explanation"]
        .as_str()
        .expect("a sentence");
    assert!(
        explanation.contains("settings file"),
        "it has to say where the values came from: {explanation}"
    );
    assert!(
        explanation.contains("registry"),
        "and what would change that: {explanation}"
    );

    device.stop();
}
