//! LAT-01: the compiled `lunalux-pattern latency --codec` binary, received
//! by real sessions, proves its own claim — **the raw stream and the
//! compressed stream carry the same frame in the same slot.**
//!
//! That claim is what lets a wall's offset between the two tiles be read
//! as the compressed path's latency and nothing else, so it is checked
//! the three ways it could fail:
//!
//! 1. **The counter is the slot.** Every received frame, on both streams,
//!    carries the counter (read off its bit-strip) its RTP timestamp says
//!    it should: `rtp == counter × 90000 / rate`. A stream that skipped a
//!    slot, or had a frame evicted, fails here.
//! 2. **The same counter is the same picture.** A frame of each stream
//!    with the same counter is byte-identical. The null codec is an
//!    identity codec and C-05's pgroup↔planar conversion is exact, so
//!    anything other than equality is the generator handing the two
//!    senders different frames.
//! 3. **No codec, no stream.** `--codec` naming a codec that is not there
//!    is refused by name, and nothing is sent.
//!
//! The codec is found the way production finds one: the null codec's
//! dylib staged in a directory `--codec-dir` points at, loaded by the
//! real loader in the pattern's own process.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecRegistry, PLUGIN_EXTENSION};
use lunalux_ports::{free_port, free_ports};
use lunalux_stream::{CodedReceiverConfig, Engine, ReceiverConfig, VideoFrame};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::pgroup::{self, PixelGroup};

/// Small, because the null codec compresses nothing: the compressed
/// stream is the whole raster again. Large enough that the latency
/// pattern agrees to draw itself.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const RATE: u32 = 30;
/// Long enough to collect a few dozen frames of each after both joins;
/// far inside the 45-second cap.
const SEND_SECONDS: f64 = 4.0;

fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// The `lunalux-codec-null` dylib cargo built for this run — a
/// dev-dependency, found by walking up from the test executable.
fn null_codec_path() -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!("liblunalux_codec_null.{PLUGIN_EXTENSION}");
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

/// A distinct scratch directory per use, removed on drop. A counter as
/// well as the pid, because `cargo test` runs these as threads of one
/// process (the lesson `lunalux-probe`'s `coded_self_test.rs` recorded).
struct Scratch(PathBuf);

static NEXT: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    fn new(what: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "lat01-{what}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }

    fn with_null_codec() -> Self {
        let dir = Self::new("codecs");
        std::fs::copy(
            null_codec_path(),
            dir.0.join(format!("null.{PLUGIN_EXTENSION}")),
        )
        .expect("the null codec copies");
        dir
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Start `lunalux-pattern latency --codec null` to the two ports for
/// `seconds`, writing its SDPs into `out`.
fn pattern(codecs: &Scratch, out: &Scratch, raw_port: u16, coded_port: u16, seconds: f64) -> Child {
    let settings = no_settings(out);
    let raw_sdp = out.path().join("raw.sdp");
    Command::new(pattern_bin())
        .args(["--config", settings.to_str().unwrap(), "latency"])
        // Not on anybody's node: a test is not a source (UI-04).
        .arg("--no-nmos")
        .args(["--size", &format!("{WIDTH}x{HEIGHT}")])
        .args(["--rate", &RATE.to_string()])
        .args(["--dest", &format!("127.0.0.1:{raw_port}")])
        .args(["--sdp-out", raw_sdp.to_str().unwrap()])
        .args(["--codec", "null"])
        .args(["--codec-dir", codecs.path().to_str().unwrap()])
        .args(["--codec-dest", &format!("127.0.0.1:{coded_port}")])
        .args(["--duration", &seconds.to_string()])
        .args(["--overlay", "off"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the pattern starts")
}

/// The raw and compressed SDPs a [`pattern`] run wrote into `out`. The
/// compressed one lands beside the raw one, named for the codec — the
/// default this test relies on rather than overrides.
fn descriptions(out: &Scratch) -> (String, String) {
    (
        wait_for_file(&out.path().join("raw.sdp"), Duration::from_secs(10)),
        wait_for_file(
            &out.path().join("raw-lunalux-null.sdp"),
            Duration::from_secs(10),
        ),
    )
}

fn raw_receiver_config(sdp: &str) -> ReceiverConfig {
    ReceiverConfig::from_stream_description(
        &lunalux_sdp::parse(sdp)
            .expect("the raw SDP parses")
            .description,
    )
    .expect("the raw stream is receivable")
}

fn coded_receiver_config(sdp: &str) -> CodedReceiverConfig {
    CodedReceiverConfig::from_stream_description(
        &lunalux_sdp::parse(sdp)
            .expect("the compressed SDP parses")
            .description,
    )
    .expect("the compressed stream is receivable")
}

/// A settings file that says nothing, so this machine's own settings
/// (interface, send range) cannot steer the run.
fn no_settings(scratch: &Scratch) -> PathBuf {
    let path = scratch.path().join("config.toml");
    std::fs::write(&path, "").expect("an empty settings file");
    path
}

/// Wait for a file the pattern writes once its senders are up.
fn wait_for_file(path: &Path, within: Duration) -> String {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path) {
            if text.contains("m=video") {
                return text;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{} never appeared", path.display());
}

/// The counter, read off a delivered frame's bit-strip — an independent
/// reader, deliberately not the pattern's own: the layout is the
/// documented one (26 cells across, a white guard at each end, 24 bits
/// MSB first, ending 90% of the way down the frame), and reading it from
/// outside is what proves a receiver can.
fn read_counter(data: &[u8]) -> Option<u64> {
    const CELLS: u32 = 26;
    let per_row = (WIDTH / 2) as usize;
    let row_bytes = per_row * pgroup::PGROUP_BYTES;
    let row = (HEIGHT * 90 / 100) as usize - 2;
    let mut groups = vec![PixelGroup::default(); per_row];
    pgroup::unpack(&data[row * row_bytes..(row + 1) * row_bytes], &mut groups).ok()?;
    let cell = WIDTH / CELLS;
    let luma = |index: u32| {
        let x = index * cell + cell / 2;
        let group = groups[(x / 2) as usize];
        if x.is_multiple_of(2) {
            group.y0
        } else {
            group.y1
        }
    };
    // Strict on purpose: the pattern draws legal white (940) and legal
    // black (64) and nothing between, so a cell that is neither is not
    // this pattern — the null codec's loss fill, 0x80 in every byte, is
    // luma ~514 and must read as *nothing*, not as a row of ones.
    let bit = |index: u32| match luma(index) {
        y if y >= 800 => Some(1u64),
        y if y <= 200 => Some(0u64),
        _ => None,
    };
    if bit(0)? != 1 || bit(CELLS - 1)? != 1 {
        return None;
    }
    (1..=24).try_fold(0u64, |value, index| Some(value << 1 | bit(index)?))
}

/// Everything one stream delivered — counter → (RTP timestamp, bytes) —
/// and how many complete frames carried no readable strip.
///
/// **No frame may be unreadable.** The receivers are bound before the
/// pattern sends its first packet (see the test), so neither joins a
/// stream partway through a frame, and every complete frame is a whole
/// one. That is the capture this test needs, not a nicety: the compressed
/// receiver can deliver a mid-frame join marked *complete*, with the units
/// it never saw filled by the null codec's loss fill (LAT-01's notes;
/// caught red-handed by TEST-02, 1 run in 12 on the-brain — the top 12
/// rows grey, the strip below them intact, so "frame 1 differs").
struct Collected {
    frames: HashMap<u64, (u32, Vec<u8>)>,
    unreadable: u32,
}

fn collect(frames: &lunalux_stream::FrameReceiver, until: Instant) -> Collected {
    let mut out = Collected {
        frames: HashMap::new(),
        unreadable: 0,
    };
    while Instant::now() < until {
        let Some(frame): Option<VideoFrame> = frames.recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        if !frame.is_complete() {
            continue; // damaged, and said so: evidence of neither claim
        }
        match read_counter(&frame.data) {
            Some(counter) => {
                out.frames
                    .insert(counter, (frame.rtp_time, frame.data.to_vec()));
            }
            None => out.unreadable += 1,
        }
    }
    out
}

#[test]
fn the_raw_and_compressed_streams_carry_the_same_frame_in_the_same_slot() {
    let codecs = Scratch::with_null_codec();
    let raw_port = free_ports(2); // and its RTCP, bound below
    let coded_port = free_port();
    // Somebody listening on the raw flow's RTCP port, so the sender's
    // reports are not answered with port-unreachable.
    let _rtcp = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, raw_port + 1));

    // **Receivers first, then the stream.** A receiver configured from the
    // SDP of the run it receives binds after that run has started sending,
    // and joins it partway through a frame — the one frame no receiver can
    // vouch for (see `Collected`). So a run of no length describes the two
    // streams first, the receivers bind from that description, and only
    // then does the real run start, into sockets already waiting for it.
    let described = Scratch::new("described");
    let describing = pattern(&codecs, &described, raw_port, coded_port, 0.0);
    let (raw_text, coded_text) = descriptions(&described);
    let described_run = describing
        .wait_with_output()
        .expect("the describing run exits");
    assert!(
        described_run.status.success(),
        "the describing run failed:\n{}",
        String::from_utf8_lossy(&described_run.stderr)
    );
    let raw_config = raw_receiver_config(&raw_text);
    let coded_config = coded_receiver_config(&coded_text);
    assert_eq!(coded_config.media_subtype, "lunalux-null");

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let raw = engine
        .add_receiver(raw_config.clone())
        .expect("the raw receiver binds");
    let registry = CodecRegistry::load_dir(codecs.path()).expect("the codec directory loads");
    let plugin = registry.find_by_id("null").expect("the null codec loads");
    let coded = engine
        .add_coded_receiver(coded_config.clone(), plugin)
        .expect("the compressed receiver binds");

    let out = Scratch::new("sdp");
    let mut pattern = pattern(&codecs, &out, raw_port, coded_port, SEND_SECONDS);
    // What the real run says it is sending must be exactly what the
    // receivers were built for, or they are proving nothing about it.
    let (raw_text, coded_text) = descriptions(&out);
    assert_eq!(
        raw_receiver_config(&raw_text),
        raw_config,
        "the run describes a different raw stream from the one described before it"
    );
    assert_eq!(
        coded_receiver_config(&coded_text),
        coded_config,
        "the run describes a different compressed stream from the one described before it"
    );

    // Both consumers at once, so neither queue backs up behind the other.
    let until = Instant::now() + Duration::from_secs_f64(SEND_SECONDS - 1.0);
    let (raw_frames, coded_frames) = std::thread::scope(|scope| {
        let raw_side = scope.spawn(|| collect(raw.frames(), until));
        let coded_side = collect(coded.frames(), until);
        (raw_side.join().expect("the raw consumer"), coded_side)
    });

    let status = pattern.wait().expect("the pattern exits");
    let mut stderr = String::new();
    std::io::Read::read_to_string(pattern.stderr.as_mut().unwrap(), &mut stderr).ok();
    assert!(status.success(), "the pattern failed:\n{stderr}");
    // Every warning but one is the pattern saying the pair slipped. The
    // one is LX-14's: a sender refused real-time priority says so, and a
    // test binary in a build tree is always refused on Linux (the
    // capability is the installed binary's). That is about the machine's
    // permission, not about the pair, and the frames below are the check
    // that the pair held anyway.
    let slipped = stderr
        .lines()
        .any(|line| line.contains("WARNING") && !line.contains("runs at ordinary priority"));
    assert!(!slipped, "the pattern says the pair slipped:\n{stderr}");
    engine.shutdown();

    for (name, collected) in [("raw", &raw_frames), ("compressed", &coded_frames)] {
        assert_eq!(
            collected.unreadable, 0,
            "{name}: a complete frame carried no strip"
        );
    }
    let raw_frames = raw_frames.frames;
    let coded_frames = coded_frames.frames;

    // 1. The counter is the slot, on both streams.
    let ticks_per_frame = 90_000 / RATE;
    for (name, frames) in [("raw", &raw_frames), ("compressed", &coded_frames)] {
        assert!(
            frames.len() >= 30,
            "{name}: only {} frames arrived",
            frames.len()
        );
        for (counter, (rtp, _)) in frames {
            assert_eq!(
                *rtp,
                (*counter as u32).wrapping_mul(ticks_per_frame),
                "{name}: frame {counter} is in the wrong slot"
            );
        }
    }

    // 2. The same counter is the same picture.
    let mut common = 0;
    for (counter, (_, raw_bytes)) in &raw_frames {
        if let Some((_, coded_bytes)) = coded_frames.get(counter) {
            assert!(
                raw_bytes == coded_bytes,
                "frame {counter} differs between the streams"
            );
            common += 1;
        }
    }
    assert!(
        common >= 30,
        "only {common} frames arrived on both streams to compare"
    );
    println!(
        "LAT-01 pair: {} raw, {} compressed, {common} compared; every frame in its own slot",
        raw_frames.len(),
        coded_frames.len()
    );
}

#[test]
fn a_codec_that_is_not_there_is_refused_by_name_and_nothing_is_sent() {
    let empty = Scratch::new("no-codecs");
    let settings = no_settings(&empty);
    // A socket where the raw stream would go: nothing may arrive on it.
    let listener = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();

    let output = Command::new(pattern_bin())
        .args(["--config", settings.to_str().unwrap(), "latency"])
        // Not on anybody's node: a test is not a source (UI-04).
        .arg("--no-nmos")
        .args(["--size", &format!("{WIDTH}x{HEIGHT}")])
        .args(["--rate", &RATE.to_string()])
        .args(["--dest", &format!("127.0.0.1:{port}")])
        .args(["--codec", "pyrowave"])
        .args(["--codec-dir", empty.path().to_str().unwrap()])
        .args(["--duration", "2"])
        .output()
        .expect("the pattern runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "it sent anyway:\n{stderr}");
    assert!(stderr.contains("no codec `pyrowave`"), "{stderr}");
    assert!(stderr.contains("Loaded: nothing"), "{stderr}");
    let mut buf = [0u8; 2048];
    assert!(
        listener.recv(&mut buf).is_err(),
        "a datagram arrived from a run that was refused"
    );
}
