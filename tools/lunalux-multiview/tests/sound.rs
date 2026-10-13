//! MV-11: the wall has sound — the machine half of the acceptance.
//!
//! The owner, 2026-09-26: *"Multiview has no sound. Multiview output also
//! has no sound."* The real binary, a node hosted here the way
//! `termination.rs` hosts one, and a real ST 2110-30 sender on loopback:
//!
//! 1. every tile has a sound receiver beside its picture, `<tile>/Audio`,
//!    described so Bench's audio-follow pairs the two;
//! 2. a controller routes the sound to tile 1's, as audio-follow would;
//! 3. tile 1 is heard (`--sound 1`), and the wall's page says so;
//! 4. the sound output — SDI embed, the converter's shape — carries it,
//!    checked sample by sample off the wire: the sound's two channels in
//!    place, silence on the other fourteen;
//! 5. the sound output's description is cut from the uncompressed
//!    picture's session (the same `o=`), which is what audio-follow reads;
//! 6. a clean quit takes every tile's sound receiver off the node.
//!
//! MV-31: the wall's sound is a mix — two tiles' sounds summed, each side
//! halved so the sum cannot clip, on a standard (stereo) sound output; and
//! `sound`, the quick way, back to one tile's pair alone at unity.
//!
//! What no test here can do is listen: the speakers, and a converter's SDI
//! output, are the owner's (SESSION-NOTES).

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;
use lunalux_ports::{free_port, free_ports};
use lunalux_stream::{AudioConfig, AudioReceiverConfig, AudioSource, Engine, SenderConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

/// A tile's picture receiver's description starts with this; its sound's
/// ends `/Audio`.
const TILE: &str = "A tile of the LunaLux multiviewer";

/// The two values the routed sound carries, channel 1 and channel 2 —
/// something a sample-by-sample check can find on the far side. Tiny on
/// purpose (about −66 dBFS): the heard tile is really on this machine's
/// speakers while the test runs, and a gate left running unattended on
/// somebody's desk must not pop.
const LEFT: i32 = 4096;
const RIGHT: i32 = -2048;

/// A stereo sound holding two values, left and right.
struct Steady(i32, i32);

impl AudioSource for Steady {
    fn fill(&mut self, _at: u64, samples: &mut [i32]) {
        for frame in samples.chunks_exact_mut(2) {
            frame[0] = self.0;
            frame[1] = self.1;
        }
    }
}

/// A real 2110-30 sender of [`Steady`] on loopback, and its description.
fn steady(
    engine: &mut Engine,
    name: &str,
    left: i32,
    right: i32,
) -> (lunalux_stream::Sender, String) {
    let config = SenderConfig::audio_only(AudioConfig::new(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        free_ports(4),
    )))
    .expect("a sendable essence")
    .with_name(name);
    let sender = engine
        .add_sender_with_audio(config, Box::new(Steady(left, right)))
        .expect("the sound starts");
    let sdp = sender.sdp();
    (sender, sdp)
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

    fn list(&self, kind: &str) -> Vec<Value> {
        let body = self
            .service
            .node()
            .read(&format!("/x-nmos/node/v1.3/{kind}"))
            .body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The tiles' sound receivers.
    fn sounds(&self) -> Vec<Value> {
        self.list("receivers")
            .into_iter()
            .filter(|r| {
                r["description"]
                    .as_str()
                    .is_some_and(|d| d.starts_with(TILE) && d.ends_with("/Audio"))
            })
            .collect()
    }

    /// A controller routes `sdp` to `receiver_id`, and the host hands the
    /// change to whoever owns the receiver.
    fn route(&self, receiver_id: &str, sdp: &str) {
        let answer = self.service.node().respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{receiver_id}/staged"),
            Some(
                &json!({
                    "sender_id": "5b1e3c2a-7d4f-4e8a-9c1b-2a3d4e5f6071",
                    "master_enable": true,
                    "transport_file": { "type": "application/sdp", "data": sdp },
                    "activation": { "mode": "activate_immediate" },
                })
                .to_string(),
            ),
        );
        assert!(
            (200..300).contains(&answer.response.status),
            "the route was refused: {}",
            answer.response.body
        );
        for change in &answer.changes {
            self.service.claim_receiver_change(change);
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

/// The wall's page, asked as a browser asks it.
fn page(port: u16) -> Option<Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET /api/v1/wall HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let body = raw.split_once("\r\n\r\n")?.1;
    serde_json::from_str(body).ok()
}

/// A change to the wall, sent as the page sends it; the wall as it then is.
fn change(port: u16, patch: &Value) -> Value {
    let body = patch.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the page answers");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "PATCH /api/v1/wall HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").expect("an HTTP answer");
    assert!(head.starts_with("HTTP/1.1 200"), "{patch} refused: {raw}");
    serde_json::from_str(body).expect("the wall, as JSON")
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

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// winit's words for a machine with no display — the skip `termination.rs`
/// and `viewer_app.rs` make for the same machine shape (a bare SSH
/// session). It can arrive at any point, since the tiles and outputs are
/// registered before the window is tried.
const NO_DISPLAY: &str = "creating the event loop";

fn drain(said: &mpsc::Receiver<String>, transcript: &mut Vec<String>) {
    while let Ok(line) = said.try_recv() {
        transcript.push(line);
    }
}

/// Wait for `ready`; `false` if the wall has gone because this machine has
/// no display, a panic with what it said if it went for any other reason.
fn until(
    what: &str,
    running: &mut Running,
    said: &mpsc::Receiver<String>,
    transcript: &mut Vec<String>,
    mut ready: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        drain(said, transcript);
        if ready() {
            return true;
        }
        if let Some(status) = running.0.try_wait().expect("waitable") {
            std::thread::sleep(Duration::from_millis(200));
            drain(said, transcript);
            if transcript.iter().any(|line| line.contains(NO_DISPLAY)) {
                return false;
            }
            panic!("the wall exited ({status}) before {what}: {transcript:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drain(said, transcript);
    panic!("waited ten seconds for {what}: {transcript:?}");
}

/// A description's session: its `o=` without the version, which is what
/// Bench's audio-follow compares (N-16).
fn session(sdp: &str) -> String {
    let line = sdp
        .lines()
        .find(|line| line.starts_with("o="))
        .expect("an o= line");
    let parts: Vec<&str> = line.split_whitespace().collect();
    format!("{} {} {}", parts[0], parts[1], parts[3..].join(" "))
}

#[test]
fn a_routed_sound_is_heard_and_leaves_on_the_sound_output_beside_the_picture() {
    let hosted = Hosted::start();
    let scratch = std::env::temp_dir().join(format!("lunalux-mv11-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let (sdp20, sdp30) = (scratch.join("wall20.sdp"), scratch.join("wall30.sdp"));

    // The sound a controller will route: a real 2110-30 sender.
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut sending = Engine::new(Arc::clone(&timebase));
    let (sender, routed) = steady(&mut sending, "mv11-sound", LEFT, RIGHT);

    let out30 = free_ports(4);
    let page_port = free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args(["--layout", "2x2", "--sound", "1", "--resend20"])
        .args(["--resend20-dest", &format!("127.0.0.1:{}", free_ports(4))])
        .args(["--resend20-size", "320x180"])
        .args(["--resend20-sdp", &sdp20.display().to_string()])
        .args(["--resend30", "--resend30-shape", "sdi-embed"])
        .args(["--resend30-dest", &format!("127.0.0.1:{out30}")])
        .args(["--resend30-sdp", &sdp30.display().to_string()])
        .args(["--codec-dir", &codec_dir().display().to_string()])
        .args(["--node-service-port", &hosted.port.to_string()])
        .args(["--page-port", &page_port.to_string()])
        // Far longer than this test: it ends the wall with SIGTERM.
        .args(["--duration", "120"])
        .env(
            "LUNALUX_CONFIG",
            "/tmp/lunalux-tests-deliberately-absent-settings.toml",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the multiviewer binary runs");
    let stderr = child.stderr.take().expect("piped");
    let (tx, said) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut running = Running(child);
    let mut transcript = Vec::new();
    let skip = |transcript: &[String]| {
        eprintln!("SKIPPED: this machine cannot open a wall window: {transcript:?}");
    };

    // 1. Every tile has a sound receiver beside its picture, described as
    //    its picture is, `/Audio` after it.
    if !until(
        "four sound receivers on the node",
        &mut running,
        &said,
        &mut transcript,
        || hosted.sounds().len() == 4,
    ) {
        return skip(&transcript);
    }
    let receivers = hosted.list("receivers");
    for sound in hosted.sounds() {
        let description = sound["description"].as_str().unwrap();
        let picture = description.trim_end_matches("/Audio");
        assert!(
            receivers
                .iter()
                .any(|r| r["description"] == picture && r["format"] == "urn:x-nmos:format:video"),
            "{description} has no picture receiver described {picture}"
        );
        assert!(sound["label"].as_str().unwrap().ends_with("/Audio"));
    }
    let tile1 = hosted
        .sounds()
        .into_iter()
        .find(|r| r["label"] == format!("{MACHINE} · Multiview 1 · Tile 1/Audio"))
        .expect("tile 1's sound receiver");

    // 2. A controller routes the sound to tile 1's.
    hosted.route(tile1["id"].as_str().unwrap(), &routed);

    // 3. Tile 1 has sound, and is heard.
    let heard = || {
        page(page_port).is_some_and(|wall| {
            wall["tiles"][0]["heard"] == true
                && wall["tiles"][0]["sound"]["channels"] == 2
                && wall["outputs"]["resend30"]["state"] == "sending"
        })
    };
    if !until(
        "tile 1 to be heard",
        &mut running,
        &said,
        &mut transcript,
        heard,
    ) {
        return skip(&transcript);
    }

    // 4. The sound output carries it, sample by sample, in the converter's
    //    shape: channels 1 and 2 in place, 3 to 16 silent.
    let out = std::fs::read_to_string(&sdp30).expect("--resend30-sdp was written");
    assert!(out.contains("L24/48000/16"), "{out}");
    assert!(out.contains("a=ptime:0.125"), "{out}");
    let parsed = lunalux_sdp::parse(&out).expect("the sound output's SDP parses");
    let mut receiving = Engine::new(timebase);
    let listener = receiving
        .add_audio_receiver(
            AudioReceiverConfig::from_stream_description(&parsed.description)
                .expect("the sound output is receivable"),
        )
        .expect("a receiver for the sound output");
    let mut samples = vec![0i32; 16 * 480];
    let carried = until(
        "the routed sound on the sound output",
        &mut running,
        &said,
        &mut transcript,
        || {
            while let Some(frame) = listener.audio().try_recv() {
                let n = frame.samples();
                if frame.unpack_into(&mut samples[..n]).is_err() {
                    continue;
                }
                if samples[..n]
                    .chunks_exact(16)
                    .all(|f| f[0] == LEFT && f[1] == RIGHT && f[2..].iter().all(|s| *s == 0))
                {
                    return true;
                }
            }
            false
        },
    );
    if !carried {
        return skip(&transcript);
    }

    // 5. Cut from the uncompressed picture's session: what audio-follow
    //    pairs a picture sender with its sound by.
    let picture = std::fs::read_to_string(&sdp20).expect("--resend20-sdp was written");
    assert_eq!(session(&out), session(&picture), "{out}\n{picture}");
    let senders = hosted.list("senders");
    assert!(
        senders
            .iter()
            .any(|s| s["label"] == format!("{MACHINE} · Multiview 1 · PGM sound")),
        "{senders:?}"
    );

    // 6. A clean quit takes the sound receivers off the node with the
    //    tiles.
    // SAFETY: a signal to a child this test started and still owns.
    unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) };
    let asked = Instant::now();
    let status = loop {
        if let Some(status) = running.0.try_wait().expect("waitable") {
            break status;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "no exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    drain(&said, &mut transcript);
    if transcript.iter().any(|line| line.contains(NO_DISPLAY)) {
        return skip(&transcript);
    }
    assert!(status.success(), "{status}: {transcript:?}");
    assert!(hosted.sounds().is_empty(), "{:?}", hosted.sounds());
    assert!(
        !hosted
            .list("senders")
            .iter()
            .any(|s| s["label"] == format!("{MACHINE} · Multiview 1 · PGM sound")),
        "the sound output is still on the node"
    );
    drop(sender);
    std::fs::remove_dir_all(scratch).ok();
}

/// Whether a stereo packet holding only `left` and `right` has arrived.
fn carries(
    listener: &lunalux_stream::AudioReceiver,
    samples: &mut [i32],
    left: i32,
    right: i32,
) -> bool {
    while let Some(frame) = listener.audio().try_recv() {
        let n = frame.samples();
        if n > samples.len() || frame.unpack_into(&mut samples[..n]).is_err() {
            continue;
        }
        if samples[..n]
            .chunks_exact(2)
            .all(|f| f[0] == left && f[1] == right)
        {
            return true;
        }
    }
    false
}

/// MV-31, the machine half of the acceptance: two tiles' sounds summed to
/// stereo on the sound output, no clipping, and the quick way back to one.
#[test]
fn two_tiles_sounds_are_summed_on_the_sound_output() {
    let hosted = Hosted::start();
    let scratch = std::env::temp_dir().join(format!("lunalux-mv31-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let sdp30 = scratch.join("wall30.sdp");

    // Two sounds, as quiet as the first test's for the same reason.
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut sending = Engine::new(Arc::clone(&timebase));
    let (one, one_sdp) = steady(&mut sending, "mv31-one", 4096, -2048);
    let (two, two_sdp) = steady(&mut sending, "mv31-two", 2048, 1024);

    let out30 = free_ports(4);
    let page_port = free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args(["--layout", "2x2", "--resend30"])
        .args(["--resend30-dest", &format!("127.0.0.1:{out30}")])
        .args(["--resend30-sdp", &sdp30.display().to_string()])
        .args(["--codec-dir", &codec_dir().display().to_string()])
        .args(["--node-service-port", &hosted.port.to_string()])
        .args(["--page-port", &page_port.to_string()])
        .args(["--duration", "120"])
        .env(
            "LUNALUX_CONFIG",
            "/tmp/lunalux-tests-deliberately-absent-settings.toml",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the multiviewer binary runs");
    let stderr = child.stderr.take().expect("piped");
    let (tx, said) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut running = Running(child);
    let mut transcript = Vec::new();
    let skip = |transcript: &[String]| {
        eprintln!("SKIPPED: this machine cannot open a wall window: {transcript:?}");
    };

    if !until(
        "four sound receivers on the node",
        &mut running,
        &said,
        &mut transcript,
        || hosted.sounds().len() == 4,
    ) {
        return skip(&transcript);
    }
    for (tile, sdp) in [("Tile 1", &one_sdp), ("Tile 2", &two_sdp)] {
        let receiver = hosted
            .sounds()
            .into_iter()
            .find(|r| r["label"] == format!("{MACHINE} · Multiview 1 · {tile}/Audio"))
            .expect("the tile's sound receiver");
        hosted.route(receiver["id"].as_str().unwrap(), sdp);
    }
    let both_have_sound = || {
        page(page_port).is_some_and(|wall| {
            wall["tiles"][0]["sound"]["channels"] == 2
                && wall["tiles"][1]["sound"]["channels"] == 2
                && wall["outputs"]["resend30"]["state"] == "sending"
        })
    };
    if !until(
        "both tiles' sounds",
        &mut running,
        &said,
        &mut transcript,
        both_have_sound,
    ) {
        return skip(&transcript);
    }
    let wall = page(page_port).unwrap();
    assert!(
        wall["wall"]["mix"].as_object().unwrap().is_empty(),
        "nothing heard yet"
    );

    // The matrix: both tiles' pairs, left and right.
    let mix = json!({ "1": { "1": "L", "2": "R" }, "2": { "1": "L", "2": "R" } });
    let wall = change(page_port, &json!({ "mix": mix }));
    assert_eq!(wall["wall"]["mix"], mix);
    assert_eq!(wall["tiles"][0]["heard"], true, "the speaker mark on both");
    assert_eq!(wall["tiles"][1]["heard"], true);
    assert_eq!(wall["tiles"][2]["heard"], false);

    let out = std::fs::read_to_string(&sdp30).expect("--resend30-sdp was written");
    assert!(out.contains("L24/48000/2"), "stereo: {out}");
    let parsed = lunalux_sdp::parse(&out).expect("the sound output's SDP parses");
    let mut receiving = Engine::new(timebase);
    let listener = receiving
        .add_audio_receiver(
            AudioReceiverConfig::from_stream_description(&parsed.description)
                .expect("the sound output is receivable"),
        )
        .expect("a receiver for the sound output");
    let mut samples = vec![0i32; 2 * 480];
    // Each side halved and summed: (4096 + 2048) / 2 and (−2048 + 1024) / 2.
    if !until(
        "the two tiles summed on the sound output",
        &mut running,
        &said,
        &mut transcript,
        || carries(&listener, &mut samples, 3072, -512),
    ) {
        return skip(&transcript);
    }

    // The quick way — a click, a number key, `sound` — is one tile's pair
    // alone, heard at unity again.
    let wall = change(page_port, &json!({ "sound": "2" }));
    assert_eq!(wall["wall"]["mix"], json!({ "2": { "1": "L", "2": "R" } }));
    assert_eq!(wall["tiles"][0]["heard"], false);
    if !until(
        "tile 2 alone on the sound output",
        &mut running,
        &said,
        &mut transcript,
        || carries(&listener, &mut samples, 2048, 1024),
    ) {
        return skip(&transcript);
    }

    // SAFETY: a signal to a child this test started and still owns.
    unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) };
    let asked = Instant::now();
    let status = loop {
        if let Some(status) = running.0.try_wait().expect("waitable") {
            break status;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "no exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    drain(&said, &mut transcript);
    if transcript.iter().any(|line| line.contains(NO_DISPLAY)) {
        return skip(&transcript);
    }
    assert!(status.success(), "{status}: {transcript:?}");
    drop((one, two));
    std::fs::remove_dir_all(scratch).ok();
}
