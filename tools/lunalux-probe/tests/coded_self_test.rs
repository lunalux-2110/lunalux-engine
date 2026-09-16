//! Self-test for `probe live` against a **compressed** stream, without
//! hardware: a real `lunalux-stream` compressed sender encoding through
//! the real null codec plugin, over a real loopback socket, with the
//! compiled `probe live` binary joining it exactly as a bench will join
//! MV-02's re-send or a coded pattern generator.
//!
//! The uncompressed twin is `live_self_test.rs`, and this file is
//! deliberately its shape: a known-exact stream in, exact counters and an
//! exit code out. What is new is that the plugin is found the way
//! production finds one — a dylib in a directory `--codec-dir` points at,
//! opened by the real loader — so a run here proves the resolution path,
//! not only the session.

use std::io::{BufRead, BufReader, Read as _};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedSenderConfig, Delivery, Engine};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};

/// Small on purpose. The null codec compresses nothing, so every frame is
/// the whole raster on the wire; this geometry keeps a whole run inside
/// the 45-second cap with room to spare while still cutting each frame
/// into many packets.
const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 30;
/// 1200 bytes is C-01's boundary and the null codec's units are 1500, so
/// every unit is split and the block-continuation path is exercised
/// rather than merely available.
const PAYLOAD_BUDGET: usize = 1200;

// ---------------------------------------------------------------------
// The plugin, staged the way production stages one
// ---------------------------------------------------------------------

/// The `lunalux-codec-null` dynamic library cargo built for this run.
///
/// A dev-dependency of this crate, which is what makes cargo build it
/// before these tests run; the `cdylib` artifact lands beside the test
/// binaries rather than being reachable by any `env!`, so it is found by
/// walking up from the test executable.
fn null_codec_path() -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!(
        "liblunalux_codec_null.{}",
        lunalux_codec_host::PLUGIN_EXTENSION
    );
    for _ in 0..3 {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// A scratch directory holding a copy of the null codec, as a codec
/// directory `--codec-dir` would point at. Removed when it drops.
struct CodecDir {
    path: PathBuf,
}

/// Hands out a distinct scratch directory to every [`CodecDir`] in this
/// process.
///
/// The process id alone is not enough and the mistake is worth recording:
/// `cargo test` runs this file's tests as threads of **one** process,
/// so every `CodecDir` in a run shares a pid — and two of them landing on
/// one path means the first to finish deletes the plugin the others are
/// still loading. `cargo nextest`, which the gate runs, gives each test
/// its own process and hides it completely. A counter is what makes the
/// name unique under both runners.
static NEXT_CODEC_DIR: AtomicU64 = AtomicU64::new(0);

impl CodecDir {
    fn with_null() -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "probe-coded-codecs-{}-{}",
            std::process::id(),
            NEXT_CODEC_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("a scratch codec directory");
        std::fs::copy(
            null_codec_path(),
            path.join(format!("null.{}", lunalux_codec_host::PLUGIN_EXTENSION)),
        )
        .expect("the null codec copies");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn plugin_from(dir: &CodecDir) -> CodecPlugin {
    CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone()
}

// ---------------------------------------------------------------------
// The stream
// ---------------------------------------------------------------------

fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("a free port")
        .local_addr()
        .expect("an address")
        .port()
}

/// One deterministic wire-native 4:2:2 10-bit frame. Content does not
/// matter here — this test checks counters, not pixels
/// (`lunalux-stream`'s `coded_loopback.rs` is where identity is asserted)
/// — but a fixed pattern keeps every run the same size.
fn frame_bytes(phase: u64) -> Vec<u8> {
    let row_bytes = WIDTH as usize / PGROUP_PIXELS * PGROUP_BYTES;
    (0..row_bytes * HEIGHT as usize)
        .map(|i| (i as u64).wrapping_mul(7).wrapping_add(phase * 31) as u8)
        .collect()
}

fn sender_config(to: u16) -> CodedSenderConfig {
    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, to),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "coded self-test".to_string();
    config.payload_budget = PAYLOAD_BUDGET;
    config.multicast_loop = false;
    config
}

/// Runs a compressed sender until `stop` is set, and hands back the SDP it
/// generated — the sender's own description, so a mistake in what the
/// sender says about itself is a mistake in what Probe does.
struct Sending {
    sdp: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Sending {
    fn start(port: u16, plugin: CodecPlugin) -> Sending {
        let (sdp_tx, sdp_rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("coded-self-test-sender".to_string())
            .spawn(move || {
                let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
                let mut engine = Engine::new(timebase);
                let sender = engine
                    .add_coded_sender(sender_config(port), &plugin)
                    .expect("a compressed sender starts");
                sdp_tx.send(sender.sdp()).expect("the SDP reaches the test");
                let mut phase = 0u64;
                while !thread_stop.load(Ordering::Acquire) {
                    let Some(mut buf) = sender.acquire() else {
                        thread::sleep(Duration::from_micros(200));
                        continue;
                    };
                    let picture = frame_bytes(phase);
                    buf[..picture.len()].copy_from_slice(&picture);
                    if sender.submit(buf) == Delivery::NoConsumer {
                        break;
                    }
                    phase += 1;
                    while sender.queued() >= 2 && !thread_stop.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_micros(200));
                    }
                }
                engine.shutdown();
            })
            .expect("the sender thread starts");
        let sdp = sdp_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the sender generates an SDP");
        Sending {
            sdp,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---------------------------------------------------------------------
// Driving the real binary
// ---------------------------------------------------------------------

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-probe")
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A settings file that exists and configures nothing, so the run does not
/// depend on whatever this machine happens to have.
fn no_settings_file(dir: &Path) -> PathBuf {
    let path = dir.join("empty-config.toml");
    std::fs::write(&path, "").expect("write empty settings file");
    path
}

struct Run {
    stdout: String,
    stderr: String,
    success: bool,
}

/// Starts the sender, waits for `probe live` to say it joined, and lets
/// the run finish. The handshake is the same one the uncompressed
/// self-test uses and exists for the same reason: without it the sender
/// can win the race and a fixed sleep only makes that less likely.
fn run_probe_live(args: &[&str], config: &Path) -> Run {
    let mut child = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", config)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe live");

    let mut stderr_reader = BufReader::new(child.stderr.take().expect("stderr piped"));
    let mut stderr = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = stderr_reader.read_line(&mut line).expect("read stderr");
        if n == 0 {
            break;
        }
        stderr.push_str(&line);
        if line.contains("probe live: joined") {
            break;
        }
    }

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_string(&mut stdout)
        .expect("read stdout to EOF (process exit)");
    let status = child.wait().expect("probe live exits");
    let mut rest = String::new();
    let _ = stderr_reader.read_to_string(&mut rest);
    stderr.push_str(&rest);
    Run {
        stdout,
        stderr,
        success: status.success(),
    }
}

/// Pulls one field's `u64` value out of a `probe live --json` line — no
/// `serde` in this workspace (conventions.md's "build our own"), and safe
/// here because `cmd_coded::render_json`'s exact shape is what this test
/// pins.
fn json_u64(line: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":");
    let start = line
        .find(&needle)
        .unwrap_or_else(|| panic!("key {key:?} not found in {line}"))
        + needle.len();
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse()
        .unwrap_or_else(|e| panic!("{key}={digits:?} in {line}: {e}"))
}

// ---------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------

/// The acceptance run: a compressed stream is received, decoded, reported
/// with the coded counters, and exits by the ruled semantics.
#[test]
fn probe_live_receives_decodes_and_reports_a_compressed_stream() {
    let dir = scratch_dir("coded_self_test");
    let config = no_settings_file(&dir);
    let codecs = CodecDir::with_null();
    let port = free_port();
    let sending = Sending::start(port, plugin_from(&codecs));
    let sdp_path = dir.join("coded_self_test.sdp");
    std::fs::write(&sdp_path, &sending.sdp).expect("write the sender's SDP");

    let run = run_probe_live(
        &[
            "live",
            sdp_path.to_str().unwrap(),
            "--codec-dir",
            codecs.path().to_str().unwrap(),
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.5",
        ],
        &config,
    );

    let lines: Vec<&str> = run.stdout.lines().filter(|l| l.starts_with('{')).collect();
    assert!(
        lines.len() >= 2,
        "expected periodic stats lines, got:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    let last = *lines.last().expect("at least one stats line");

    // It took the compressed path, and said so in the schema rather than
    // leaving a consumer to infer it.
    assert!(last.contains("\"kind\":\"coded\""), "{last}");
    assert!(last.contains("\"coded_schema\":1"), "{last}");
    assert!(
        last.contains("\"media_subtype\":\"lunalux-null\""),
        "{last}"
    );
    // It resolved the plugin by the subtype the stream declared.
    assert!(
        run.stderr.contains("LunaLux null codec"),
        "the run should name the codec it decoded with:\n{}",
        run.stderr
    );

    // Frames actually arrived and were actually decoded.
    assert!(
        json_u64(last, "frames_delivered") > 0,
        "no frames arrived:\n{last}"
    );
    assert!(
        json_u64(last, "units_decoded") > 0,
        "no coded units reached the decoder:\n{last}"
    );
    assert!(
        json_u64(last, "coded_bytes") > 0,
        "no coded bytes counted:\n{last}"
    );
    assert_eq!(json_u64(last, "frames_dropped_decode"), 0, "{last}");
    assert_eq!(json_u64(last, "units_refused"), 0, "{last}");
    assert_eq!(json_u64(last, "parse_errors_payload"), 0, "{last}");
    assert_eq!(json_u64(last, "parse_errors_rtp"), 0, "{last}");

    // The human line for the same stream, off the same sender: the stats
    // line a bench reads has to carry the coded snapshot's numbers, not a
    // raw line with zeros in it.
    let text = run_probe_live(
        &[
            "live",
            sdp_path.to_str().unwrap(),
            "--codec-dir",
            codecs.path().to_str().unwrap(),
            "--interval",
            "0.2",
            "--duration",
            "0.6",
        ],
        &config,
    );
    let line = text
        .stdout
        .lines()
        .next_back()
        .expect("a closing stats line");
    eprintln!("the compressed stats line:\n{line}");
    assert!(line.contains("(video/lunalux-null)"), "{line}");
    assert!(line.contains("delivered"), "{line}");
    assert!(line.contains("units"), "{line}");
    assert!(line.contains("Mbps coded"), "{line}");
    assert!(line.contains("decode mean"), "{line}");
    assert!(
        text.success,
        "a clean compressed run exits clean:\n{}\n{}",
        text.stdout, text.stderr
    );

    drop(sending);
}

/// A run pointed at a directory with no plugin for this stream says which
/// plugin it wanted, and fails rather than pretending.
#[test]
fn a_missing_plugin_names_the_one_it_wanted() {
    let dir = scratch_dir("coded_self_test_missing");
    let config = no_settings_file(&dir);
    let codecs = CodecDir::with_null();
    let port = free_port();
    let sending = Sending::start(port, plugin_from(&codecs));
    let sdp_path = dir.join("missing_plugin.sdp");
    std::fs::write(&sdp_path, &sending.sdp).expect("write the sender's SDP");

    let empty = dir.join("no-codecs-here");
    std::fs::create_dir_all(&empty).expect("an empty codec directory");

    let run = run_probe_live(
        &[
            "live",
            sdp_path.to_str().unwrap(),
            "--codec-dir",
            empty.to_str().unwrap(),
            "--duration",
            "1.0",
        ],
        &config,
    );

    assert!(
        !run.success,
        "a stream nothing can decode is not a clean run"
    );
    assert!(
        run.stderr.contains("video/lunalux-null"),
        "the refusal must name the plugin it wanted:\n{}",
        run.stderr
    );
    assert!(
        run.stderr.contains(&empty.display().to_string()),
        "and where it looked:\n{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("probe codecs"),
        "and how to find out what is there:\n{}",
        run.stderr
    );
    drop(sending);
}

/// `probe codecs` over a directory holding the null codec, and over an
/// empty one — the second is a normal empty result, not an error.
#[test]
fn probe_codecs_lists_a_test_directory_and_an_empty_one_is_normal() {
    let codecs = CodecDir::with_null();
    let listing = Command::new(probe_bin())
        .args(["codecs", "--codec-dir", codecs.path().to_str().unwrap()])
        .output()
        .expect("probe codecs runs");
    assert!(listing.status.success());
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(text.contains("video/lunalux-null"), "{text}");
    assert!(text.contains("LunaLux null codec (identity)"), "{text}");
    assert!(text.contains("encode, decode"), "{text}");
    assert!(text.contains("4:2:2"), "{text}");

    let dir = scratch_dir("coded_self_test_empty_codecs");
    let empty = dir.join("empty");
    std::fs::create_dir_all(&empty).expect("an empty codec directory");
    let listing = Command::new(probe_bin())
        .args(["codecs", "--codec-dir", empty.to_str().unwrap()])
        .output()
        .expect("probe codecs runs");
    assert!(
        listing.status.success(),
        "an empty codec directory is a normal empty result, not a failure"
    );
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(text.contains("no codecs loaded"), "{text}");
    assert!(!text.contains("did not load"), "{text}");
}

/// The honesty fix, seen from the tool an operator actually runs: a
/// compressed SDP handed to a build with no codec directory at all is
/// still never received as ST 2110-20. Before C-06 this joined the group
/// and reported the bitstream as damaged pixels.
#[test]
fn a_compressed_sdp_is_never_reported_as_uncompressed() {
    let dir = scratch_dir("coded_self_test_honesty");
    let config = no_settings_file(&dir);
    let sdp = format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=compressed\r\n\
         t=0 0\r\n\
         m=video {} RTP/AVP 97\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:97 pyrowave/90000\r\n\
         a=fmtp:97 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
         exactframerate=60\r\n",
        free_port()
    );
    let sdp_path = dir.join("pyrowave.sdp");
    std::fs::write(&sdp_path, sdp).expect("write the compressed SDP");

    let empty = dir.join("no-codecs");
    std::fs::create_dir_all(&empty).expect("an empty codec directory");
    let run = run_probe_live(
        &[
            "live",
            sdp_path.to_str().unwrap(),
            "--codec-dir",
            empty.to_str().unwrap(),
            "--duration",
            "1.0",
        ],
        &config,
    );

    assert!(!run.success);
    assert!(
        run.stderr.contains("video/pyrowave"),
        "the essence must be named:\n{}",
        run.stderr
    );
    // And nothing anywhere reported it as a received uncompressed stream.
    assert!(
        !run.stdout.contains("frames "),
        "no uncompressed stats line may be printed for a compressed stream:\n{}",
        run.stdout
    );
}
