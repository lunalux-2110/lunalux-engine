//! MV-14: a wall with no window and no display.
//!
//! The real binary, run the way LunaLux starts a wall on a headless box
//! (`--wall 1 --headless`), with every display variable taken away and a
//! settings folder of its own. What a headless wall must still be:
//!
//! - **a saved wall** that starts with the machine, made so on creation;
//! - **its page**, saying it is headless;
//! - **its output**, sending — paced by its own clock, since there is no
//!   vsync to present at;
//! - **its tiles**, on the node;
//! - **its picture**, as a PNG from the page;
//! - **a clean quit** on `SIGTERM`, off the node.
//!
//! On macOS there is always a window server, so not touching it is shown by
//! the display variables being gone on Linux, where `linux-gate.sh` runs in
//! a bare SSH session: before MV-14 a wall there could not start at all
//! (`termination.rs` skips for exactly that reason).
//!
//! The host is `termination.rs`'s: a `Service` and a `Node` behind loopback
//! HTTP. Bench is not started.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;
use lunalux_ports::free_port;

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

/// The description every tile is registered with starts with this.
const TILE: &str = "A tile of the LunaLux multiviewer";

/// What a controller calls wall 1's compressed output.
const SENDER_LABEL: &str = "Multiview 1 · PGM";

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

    fn read(&self, path: &str) -> Vec<Value> {
        let body = self.service.node().read(path).body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn advertised_sender(&self, label: &str) -> Option<Value> {
        self.read("/x-nmos/node/v1.3/senders")
            .into_iter()
            .find(|sender| sender["label"] == format!("{MACHINE} · {label}"))
    }

    /// The wall's tiles' pictures the node advertises as receivers.
    fn tiles(&self) -> Vec<Value> {
        self.read("/x-nmos/node/v1.3/receivers")
            .into_iter()
            .filter(|receiver| {
                receiver["description"]
                    .as_str()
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

/// Where the null codec's plugin was built for this run.
fn codec_dir() -> PathBuf {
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

/// A folder of the test's own, removed when it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-mv14-{}-{}",
            std::process::id(),
            free_port()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A wall this test started, killed if the test fails before it quits.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// One request to the wall's page: the status and the body.
fn get(port: u16, path: &str) -> Option<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let status = String::from_utf8_lossy(&raw[..split])
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((status, raw[split + 4..].to_vec()))
}

fn wall(port: u16) -> Option<Value> {
    let (status, body) = get(port, "/api/v1/wall")?;
    (status == 200).then(|| serde_json::from_slice(&body).ok())?
}

fn drain(said: &mpsc::Receiver<String>, transcript: &mut Vec<String>) {
    while let Ok(line) = said.try_recv() {
        transcript.push(line);
    }
}

/// Wait for `ready`, failing with the wall's own words if it never comes
/// or the wall exits first.
fn until(
    what: &str,
    running: &mut Running,
    said: &mpsc::Receiver<String>,
    transcript: &mut Vec<String>,
    mut ready: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        drain(said, transcript);
        if ready() {
            return;
        }
        if let Some(status) = running.0.try_wait().expect("waitable") {
            std::thread::sleep(Duration::from_millis(200));
            drain(said, transcript);
            panic!("the wall exited ({status}) before {what}: {transcript:#?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    drain(said, transcript);
    panic!("waited fifteen seconds for {what}: {transcript:#?}");
}

/// A PNG's width and height, from its header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    (png.len() > 24 && png.starts_with(b"\x89PNG\r\n\x1a\n") && &png[12..16] == b"IHDR").then(
        || {
            let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
            (word(16), word(20))
        },
    )
}

/// How many pixels inside `(x, y, w, h)` of an 8-bit RGB PNG are not black.
fn lit_pixels(png: &[u8], (x0, y0, w, h): (usize, usize, usize, usize)) -> usize {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .expect("a PNG");
    let mut pixels = vec![0; reader.output_buffer_size().expect("a size")];
    let frame = reader.next_frame(&mut pixels).expect("a frame");
    let stride = frame.line_size;
    let channels = frame.color_type.samples();
    (y0..y0 + h)
        .flat_map(|y| (x0..x0 + w).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let at = y * stride + x * channels;
            pixels[at..at + 3].iter().any(|&v| v > 16)
        })
        .count()
}

/// Whether anything in `dir` (or below it) names wall `id` — a login item
/// a headless wall must not have written.
fn mentions(dir: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            mentions(&path, needle)
        } else {
            std::fs::read_to_string(&path).is_ok_and(|text| text.contains(needle))
        }
    })
}

/// **MV-14's wall, start to finish, with no display.**
#[test]
fn a_headless_wall_sends_shows_its_picture_and_quits_off_the_node() {
    let hosted = Hosted::start();
    let scratch = Scratch::new();
    let home = scratch.0.join("home");
    std::fs::create_dir_all(&home).expect("a home of its own");
    let config = scratch.0.join("config.toml");
    let page_port = free_port();
    // The output's destination: a socket of this test's own, so what the
    // wall sends is counted where it lands.
    let catcher = UdpSocket::bind("127.0.0.1:0").expect("a free UDP port");
    catcher
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("a read timeout");
    let dest = catcher.local_addr().expect("bound").port();

    let mut command = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"));
    command
        .args([
            "--wall",
            "1",
            "--headless",
            "--config",
            &config.display().to_string(),
            "--page-port",
            &page_port.to_string(),
            "--node-service-port",
            &hosted.port.to_string(),
            "--codec-dir",
            &codec_dir().display().to_string(),
            // This run's output, from the command line: the saved wall
            // keeps its own (off), which is the MV-10 rule for flags.
            "--resend",
            "--resend-dest",
            &format!("127.0.0.1:{dest}"),
            "--resend-size",
            "320x180",
            "--codec",
            "null",
        ])
        // No display of any kind, and nowhere real to write a login item.
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("the multiviewer binary runs");
    let stderr = child.stderr.take().expect("piped");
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
    let mut running = Running(child);
    let mut transcript = Vec::new();

    // The page, saying what the wall is.
    let mut described = None;
    until(
        "the wall's page to say its window is open",
        &mut running,
        &said,
        &mut transcript,
        || {
            described = wall(page_port).filter(|w| w["window"]["open"] == true);
            described.is_some()
        },
    );
    let described = described.expect("just seen");
    assert_eq!(
        described["window"]["headless"], true,
        "the page should say the wall is headless: {described:#}"
    );
    assert_eq!(
        described["wall"]["open_at_login"], true,
        "a wall made headless starts with the machine"
    );

    // Saved that way, where the engine reads it.
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(scratch.0.join("walls/1.json")).expect("wall 1 is saved"),
    )
    .expect("a wall file is JSON");
    assert_eq!(saved["open_at_login"], true, "on disk: {saved:#}");

    // On the node: its four tiles and its output.
    until(
        "the wall's four tiles and its output on the node",
        &mut running,
        &said,
        &mut transcript,
        || hosted.tiles().len() == 4 && hosted.advertised_sender(SENDER_LABEL).is_some(),
    );

    // Sending, at a rate only its own clock can be keeping: a second of
    // datagrams at 60 fps is far more than one.
    let mut datagram = vec![0u8; 65_536];
    let mut frames_of_packets = 0usize;
    let counting_from = Instant::now();
    while counting_from.elapsed() < Duration::from_secs(1) {
        if catcher.recv(&mut datagram).is_ok() {
            frames_of_packets += 1;
        }
    }
    assert!(
        frames_of_packets > 30,
        "a headless wall's output should be sending; {frames_of_packets} datagrams in a second: \
         {transcript:#?}"
    );

    // Its picture, from the page.
    let (status, png) = get(page_port, "/api/v1/wall/snapshot").expect("the page answers");
    assert_eq!(
        status,
        200,
        "the snapshot should be a picture: {}",
        String::from_utf8_lossy(&png)
    );
    assert_eq!(
        png_size(&png),
        Some(lunalux_view::app::HEADLESS_PICTURE),
        "a headless wall's picture is a broadcast raster"
    );
    // The wall, not a window's furniture: no MENU button top-left, which
    // a window shows for its first thirty seconds (MV-17) and a headless
    // wall has no pointer for. With nothing routed, that corner is black.
    // Found by driving the engine's wall, whose first picture had one.
    let lit = lit_pixels(&png, (0, 0, 200, 60));
    assert_eq!(
        lit, 0,
        "a headless wall's picture has {lit} lit pixels in its top-left corner, where a \
         window's MENU button goes"
    );

    // No login item: the engine starts a headless wall, not a desktop.
    assert!(
        !mentions(&home, "--headless"),
        "a headless wall wrote a login item under {}",
        home.display()
    );

    // SAFETY: a signal to a child this test started and still owns.
    let asked = Instant::now();
    unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) };
    let status = loop {
        drain(&said, &mut transcript);
        if let Some(status) = running.0.try_wait().expect("waitable") {
            break status;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "the wall did not exit within 5 s of SIGTERM: {transcript:#?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    drain(&said, &mut transcript);
    assert!(
        status.success(),
        "the wall exited with {status}, not 0: {transcript:#?}"
    );
    assert!(
        asked.elapsed() <= Duration::from_secs(2),
        "the wall took {:?} to quit",
        asked.elapsed()
    );
    assert!(
        hosted.advertised_sender(SENDER_LABEL).is_none(),
        "the wall's output is still on the node after it quit"
    );
    assert!(
        hosted.tiles().is_empty(),
        "the wall's tiles are still on the node after it quit"
    );
}

/// The command line of every process whose own includes `needle`.
fn command_lines_with(needle: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-axww", "-o", "args="])
        .output()
        .expect("ps runs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(needle) && !line.contains("ps -axww"))
        .map(str::to_string)
        .collect()
}

/// **A wall the engine started stops with the engine, even after its page
/// restarted it** (MV-14). The engine starts each wall `--watch-parent
/// <engine>`; the page's Restart starts the wall's successor itself, and
/// before MV-14 the successor was nobody's — found by driving a headless
/// engine, whose restarted wall outlived it.
#[test]
fn a_restarted_wall_still_stops_with_whoever_started_it() {
    let hosted = Hosted::start();
    let scratch = Scratch::new();
    let home = scratch.0.join("home");
    std::fs::create_dir_all(&home).expect("a home of its own");
    let config = scratch.0.join("config.toml");
    let page_port = free_port();
    // The engine, played by a process that does nothing but stay up.
    let mut engine = Running(
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("a stand-in engine"),
    );
    let engine_pid = engine.0.id();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args([
            "--wall",
            "1",
            "--headless",
            "--config",
            &config.display().to_string(),
            "--page-port",
            &page_port.to_string(),
            "--node-service-port",
            &hosted.port.to_string(),
            "--watch-parent",
            &engine_pid.to_string(),
        ])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the multiviewer binary runs");
    let stderr = child.stderr.take().expect("piped");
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
    let mut running = Running(child);
    let mut transcript = Vec::new();
    until(
        "the wall's page",
        &mut running,
        &said,
        &mut transcript,
        || wall(page_port).is_some_and(|w| w["window"]["open"] == true),
    );

    // The page's port, saved (a typed `--page-port` lasts one run, MV-10),
    // so the wall comes back where this test looks for it.
    let mut stream = TcpStream::connect(("127.0.0.1", page_port)).expect("the page");
    let body = format!("{{\"page_port\":{page_port}}}");
    write!(
        stream,
        "PATCH /api/v1/wall HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("asked");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    // Restart, as the page's button does.
    let mut stream = TcpStream::connect(("127.0.0.1", page_port)).expect("the page");
    write!(
        stream,
        "POST /api/v1/wall/restart HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\
         Connection: close\r\n\r\n"
    )
    .expect("asked");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    // The first wall goes; its successor comes up on the same page.
    let deadline = Instant::now() + Duration::from_secs(15);
    while running.0.try_wait().expect("waitable").is_none() {
        assert!(
            Instant::now() < deadline,
            "the first wall did not hand over"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let successor = loop {
        let lines = command_lines_with(&config.display().to_string());
        if let Some(line) = lines.first() {
            if wall(page_port).is_some_and(|w| w["window"]["open"] == true) {
                break line.clone();
            }
        }
        assert!(
            Instant::now() < deadline,
            "the wall did not come back after Restart: {:#?} {:?}",
            {
                drain(&said, &mut transcript);
                &transcript
            },
            command_lines_with(&config.display().to_string())
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let pid_of = |line: &str| -> Option<u32> {
        let out = Command::new("pgrep")
            .args(["-f", &config.display().to_string()])
            .output()
            .ok()?;
        let _ = line;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()?
            .trim()
            .parse()
            .ok()
    };
    // Whatever happens below, the successor is not left behind.
    struct Pid(Option<u32>);
    impl Drop for Pid {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                // SAFETY: a signal to a process this test caused to start.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
    }
    let successor_pid = Pid(pid_of(&successor));
    assert!(
        successor.contains(&format!("--watch-parent {engine_pid}")),
        "the restarted wall should still follow its engine: {successor}"
    );
    assert!(
        successor.contains("--headless"),
        "the restarted wall should still be headless: {successor}"
    );

    // Where the watch is enforced (P-03's kqueue, MV-27's pidfd), the
    // engine going takes the restarted wall with it — though the process
    // that started it was its predecessor, long gone, which is what a
    // watch on "whoever started me" would have followed instead.
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        let _ = engine.0.kill();
        let _ = engine.0.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !command_lines_with(&config.display().to_string()).is_empty() {
            assert!(
                Instant::now() < deadline,
                "the restarted wall outlived its engine"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    drop(successor_pid);
    drop(engine);
}

/// Every file under `dir` whose path has `part` in it and ends in `.jsonl`.
fn logs_under(dir: &Path, part: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                logs_under(&path, part)
            } else if path.to_string_lossy().contains(part)
                && path.extension().is_some_and(|e| e == "jsonl")
            {
                vec![path]
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// **LX-18: a wall the engine starts while Settings' run log is on.** The
/// engine gave it a bare `--log`, which the wall refused ("a value is
/// required for '--log [<PATH>]'") and exited 2 — TOOL-08's finding 5.
/// Started here with the engine's own arguments, built by the engine's own
/// functions, and two more flags after the `--log` (the shape that was
/// reported): it runs, and it writes its log.
#[test]
fn a_wall_the_engine_starts_with_the_run_log_on_runs_and_logs() {
    let hosted = Hosted::start();
    let scratch = Scratch::new();
    let home = scratch.0.join("home");
    std::fs::create_dir_all(&home).expect("a home of its own");
    let config = scratch.0.join("config.toml");
    let results = scratch.0.join("results");
    std::fs::write(
        &config,
        format!("[bench]\nresults = \"{}\"\n", results.display()),
    )
    .expect("a settings file");
    let page_port = free_port();

    let engine_args = lunalux_bench::launcher::launch_args(
        &lunalux_bench::walls::wall_args("1", &config, hosted.port),
        std::process::id(),
        true,
    );
    assert_eq!(engine_args.last().map(String::as_str), Some("--log"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"));
    command
        .args(&engine_args)
        .args([
            "--page-port",
            &page_port.to_string(),
            "--codec-dir",
            &codec_dir().display().to_string(),
        ])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_DATA_HOME")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("the multiviewer binary runs");
    let stderr = child.stderr.take().expect("piped");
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
    let mut running = Running(child);
    let mut transcript = Vec::new();

    until(
        "the wall's page to answer",
        &mut running,
        &said,
        &mut transcript,
        || wall(page_port).is_some(),
    );
    until(
        "the wall's run log",
        &mut running,
        &said,
        &mut transcript,
        || !logs_under(&results, "multiview").is_empty(),
    );
}
