//! Oracle regression tests: drives the compiled `lunalux-probe` binary
//! against the Blackmagic 2110 IP Converter captures under `fixtures/`
//! (see their `.md` sidecars for capture provenance) — the M1 milestone's
//! manual "Probe decodes real hardware correctly" check, made permanent.
//!
//! Follows `tests/synthetic_fixture.rs`'s binary-driving pattern, but reads
//! the checked-in oracle pcaps/SDPs instead of building a synthetic
//! capture. Fixtures are Git LFS objects: a checkout without `git lfs
//! pull` (or a shallow/no-fixtures checkout) has only pointer text or no
//! file at all, and these tests must skip loudly rather than fail red for
//! contributors in that state.

use std::path::{Path, PathBuf};
use std::process::Command;

/// One oracle fixture's known-ground-truth parameters (from its `.md`/`.sdp`
/// sidecars), used to check `probe`'s decode against reality rather than
/// against another run of `probe` itself.
struct OracleFixture {
    pcap_name: &'static str,
    sdp_name: &'static str,
    width: u32,
    height: u32,
    payload_type: u8,
    dst_ip: &'static str,
    dst_port: u16,
    expected_fps: f64,
    frame_count: usize,
    stats_golden: &'static str,
}

/// Standard 100% (full-saturation) 8-bar colour-bar pattern, left to right:
/// White, Yellow, Cyan, Green, Magenta, Red, Blue, Black — the pattern the
/// hardware generator fed both captures (confirmed against the same
/// primaries `st2110_core::convert`'s own golden vectors use). Independent
/// of `lunalux-probe`'s decode path: these are the textbook RGB values for
/// each bar, not a value read back from our own output.
const EXPECTED_BARS: [(u8, u8, u8); 8] = [
    (255, 255, 255), // white
    (255, 255, 0),   // yellow
    (0, 255, 255),   // cyan
    (0, 255, 0),     // green
    (255, 0, 255),   // magenta
    (255, 0, 0),     // red
    (0, 0, 255),     // blue
    (0, 0, 0),       // black
];

const BMD_1080P60: OracleFixture = OracleFixture {
    pcap_name: "bmd_1080p60_colorbars.pcap",
    sdp_name: "bmd_1080p60_colorbars.sdp",
    width: 1920,
    height: 1080,
    payload_type: 96,
    dst_ip: "239.10.10.1",
    dst_port: 5004,
    expected_fps: 60.0,
    frame_count: 5,
    stats_golden: "oracle_bmd_1080p60_stats.json",
};

const BMD_720P60: OracleFixture = OracleFixture {
    pcap_name: "bmd_720p60_colorbars.pcap",
    sdp_name: "bmd_720p60_colorbars.sdp",
    width: 1280,
    height: 720,
    payload_type: 96,
    dst_ip: "239.10.10.1",
    dst_port: 5004,
    expected_fps: 60.0,
    frame_count: 5,
    stats_golden: "oracle_bmd_720p60_stats.json",
};

/// How far a capture's measured cadence may drift from the SDP's declared
/// `exactframerate` — real network capture timing, not a synthetic clock,
/// per the fixtures' `.md` sidecars (`~60.12`/`~59.98` observed).
const FPS_TOLERANCE: f64 = 1.0;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

enum FixtureStatus {
    Ready(PathBuf),
    Missing,
    LfsPointer,
}

/// LFS smudges a real object on checkout; without `git lfs pull` (or on a
/// system with no `git-lfs` filter installed) the file on disk is instead
/// the ~130-byte pointer text `git-lfs` itself writes, always starting with
/// this line.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs";

fn check_fixture(name: &str) -> FixtureStatus {
    let path = fixtures_dir().join(name);
    let Ok(data) = std::fs::read(&path) else {
        return FixtureStatus::Missing;
    };
    if data.starts_with(LFS_POINTER_PREFIX) {
        return FixtureStatus::LfsPointer;
    }
    FixtureStatus::Ready(path)
}

/// Resolves a fixture to its path, or prints a loud skip message and
/// returns `None` — callers early-return the test (a skip, not a failure)
/// when this happens.
fn require_fixture(name: &str) -> Option<PathBuf> {
    match check_fixture(name) {
        FixtureStatus::Ready(path) => Some(path),
        FixtureStatus::Missing => {
            eprintln!(
                "SKIPPING oracle test: fixture {name} not found under fixtures/ \
                 — this checkout may be missing Git LFS fixtures entirely."
            );
            None
        }
        FixtureStatus::LfsPointer => {
            eprintln!(
                "SKIPPING oracle test: fixture {name} is an unfetched Git LFS \
                 pointer, not the real pcap — run `git lfs pull` and re-run tests."
            );
            None
        }
    }
}

/// Both a fixture's pcap and its SDP sidecar must be present (and fetched)
/// for a test to run; `None` if either is missing, having already printed
/// the specific skip reason.
fn require_fixture_pair(fx: &OracleFixture) -> Option<(PathBuf, PathBuf)> {
    let pcap = require_fixture(fx.pcap_name)?;
    let sdp = require_fixture(fx.sdp_name)?;
    Some((pcap, sdp))
}

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-probe")
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_probe(args: &[&str]) -> String {
    let output = Command::new(probe_bin())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("running probe {args:?}: {e}"));
    assert!(
        output.status.success(),
        "probe {args:?} failed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Facts about a stream scraped from `probe info`'s text output — the only
/// place geometry and cadence are reported (`stats --json` doesn't carry
/// geometry at all).
struct InfoFacts {
    dst_ip: String,
    dst_port: u16,
    payload_type: u8,
    width: u32,
    height: u32,
    fps: f64,
}

fn parse_info_output(stdout: &str) -> InfoFacts {
    let mut dst_ip = None;
    let mut dst_port = None;
    let mut payload_type = None;
    let mut width = None;
    let mut height = None;
    let mut fps = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("stream ") {
            let addr = rest
                .split_whitespace()
                .next()
                .expect("stream line has addr");
            let (ip, port) = addr.split_once(':').expect("addr is ip:port");
            dst_ip = Some(ip.to_string());
            dst_port = Some(port.parse().expect("port is numeric"));
        } else if let Some(rest) = line.strip_prefix("payload_type: ") {
            payload_type = Some(rest.parse().expect("payload_type is numeric"));
        } else if let Some(rest) = line.strip_prefix("geometry: ") {
            let dims = rest
                .split_whitespace()
                .next()
                .expect("geometry line has dims");
            let (w, h) = dims.split_once('x').expect("dims are WxH");
            width = Some(w.parse().expect("width is numeric"));
            height = Some(h.parse().expect("height is numeric"));
        } else if let Some(rest) = line.strip_prefix("frame_cadence: ") {
            let start = rest.rfind("(~").expect("frame_cadence has fps in parens");
            let tail = &rest[start + 2..];
            let end = tail.find(" fps").expect("fps suffix present");
            fps = Some(tail[..end].parse().expect("fps is numeric"));
        }
    }

    InfoFacts {
        dst_ip: dst_ip.expect("stream line present"),
        dst_port: dst_port.expect("stream line present"),
        payload_type: payload_type.expect("payload_type line present"),
        width: width.expect("geometry line present"),
        height: height.expect("geometry line present"),
        fps: fps.expect("frame_cadence line present"),
    }
}

fn info_matches_ground_truth(fx: &OracleFixture) {
    let Some((pcap, _sdp)) = require_fixture_pair(fx) else {
        return;
    };

    let stdout = run_probe(&["info", pcap.to_str().unwrap()]);
    let facts = parse_info_output(&stdout);

    assert_eq!(facts.dst_ip, fx.dst_ip, "multicast address mismatch");
    assert_eq!(facts.dst_port, fx.dst_port, "port mismatch");
    assert_eq!(facts.payload_type, fx.payload_type, "payload type mismatch");
    assert_eq!(facts.width, fx.width, "width mismatch");
    assert_eq!(facts.height, fx.height, "height mismatch");
    assert!(
        (facts.fps - fx.expected_fps).abs() <= FPS_TOLERANCE,
        "cadence {} fps too far from expected {} fps",
        facts.fps,
        fx.expected_fps
    );

    let stats_text = run_probe(&["stats", pcap.to_str().unwrap()]);
    assert!(
        stats_text.lines().any(|l| l.trim() == "loss: none"),
        "expected zero packet loss, got:\n{stats_text}"
    );
}

fn stats_json_matches_golden(fx: &OracleFixture) {
    let Some((pcap, _sdp)) = require_fixture_pair(fx) else {
        return;
    };

    let stdout = run_probe(&["stats", "--json", pcap.to_str().unwrap()]);
    let golden = std::fs::read_to_string(golden_path(fx.stats_golden)).unwrap_or_else(|e| {
        panic!(
            "reading golden {}: {e}",
            golden_path(fx.stats_golden).display()
        )
    });
    assert_eq!(
        stdout, golden,
        "stats --json for {} does not match golden {}",
        fx.pcap_name, fx.stats_golden
    );
}

fn dump_bar_colors_are_pixel_correct(fx: &OracleFixture) {
    let Some((pcap, _sdp)) = require_fixture_pair(fx) else {
        return;
    };

    let dir = scratch_dir(fx.pcap_name);
    let png_dir = dir.join("png");
    run_probe(&[
        "dump",
        pcap.to_str().unwrap(),
        "--png",
        png_dir.to_str().unwrap(),
    ]);

    let mut entries: Vec<PathBuf> = std::fs::read_dir(&png_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    assert_eq!(
        entries.len(),
        fx.frame_count,
        "expected {} frames from {}: {entries:?}",
        fx.frame_count,
        fx.pcap_name
    );

    let bar_width = fx.width / EXPECTED_BARS.len() as u32;
    assert_eq!(
        bar_width * EXPECTED_BARS.len() as u32,
        fx.width,
        "bar count must evenly divide fixture width"
    );

    for path in &entries {
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            !name.contains("incomplete"),
            "unexpected incomplete frame in {}: {name}",
            fx.pcap_name
        );

        let rgb = decode_png_rgb8(path, fx.width, fx.height);
        let row = fx.height / 2;
        let row_start = row as usize * fx.width as usize * 3;
        for (bar_index, expected) in EXPECTED_BARS.iter().enumerate() {
            let x = bar_width * bar_index as u32 + bar_width / 2;
            let px = row_start + x as usize * 3;
            let actual = (rgb[px], rgb[px + 1], rgb[px + 2]);
            assert_eq!(
                actual, *expected,
                "{}: bar {bar_index} center pixel mismatch in {name}",
                fx.pcap_name
            );
        }
    }
}

fn decode_png_rgb8(path: &Path, expected_width: u32, expected_height: u32) -> Vec<u8> {
    let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
    let decoder = png::Decoder::new(file);
    let mut reader = decoder.read_info().unwrap();
    assert_eq!(reader.info().width, expected_width);
    assert_eq!(reader.info().height, expected_height);
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut buf).unwrap();
    buf
}

/// Cross-checks the fixture's own SDP (captured from the device's IS-05
/// transportfile — see the `.md` sidecar) against what `probe` infers from
/// the pcap: two independently-sourced descriptions of the same stream that
/// must agree on geometry, rate, and multicast destination.
fn sdp_agrees_with_pcap(fx: &OracleFixture) {
    let Some((pcap, sdp)) = require_fixture_pair(fx) else {
        return;
    };

    let sdp_text = std::fs::read_to_string(&sdp).unwrap();
    let outcome = lunalux_sdp::parse(&sdp_text).unwrap_or_else(|e| {
        panic!("parsing fixture SDP {}: {e}", sdp.display());
    });
    let media = outcome
        .description
        .media
        .first()
        .expect("fixture SDP has a media section");
    let video = media
        .video_format
        .as_ref()
        .expect("fixture SDP media is a 2110-20 video format");
    let conn = media
        .connection
        .as_ref()
        .or(outcome.description.connection.as_ref())
        .expect("fixture SDP has connection data");
    let rtpmap = media
        .rtpmap
        .first()
        .expect("fixture SDP media has an rtpmap");
    let sdp_fps = video.exactframerate.num as f64 / video.exactframerate.den as f64;

    let stdout = run_probe(&["info", pcap.to_str().unwrap()]);
    let facts = parse_info_output(&stdout);

    assert_eq!(video.width, facts.width, "SDP/pcap width disagree");
    assert_eq!(video.height, facts.height, "SDP/pcap height disagree");
    assert_eq!(
        conn.address, facts.dst_ip,
        "SDP/pcap multicast address disagree"
    );
    assert_eq!(media.port, facts.dst_port, "SDP/pcap port disagree");
    assert_eq!(
        rtpmap.payload_type, facts.payload_type,
        "SDP/pcap payload type disagree"
    );
    assert!(
        (sdp_fps - facts.fps).abs() <= FPS_TOLERANCE,
        "SDP exactframerate {sdp_fps} disagrees with pcap-measured {} fps",
        facts.fps
    );
}

#[test]
fn info_matches_ground_truth_1080p60() {
    info_matches_ground_truth(&BMD_1080P60);
}

#[test]
fn info_matches_ground_truth_720p60() {
    info_matches_ground_truth(&BMD_720P60);
}

#[test]
fn stats_json_matches_golden_1080p60() {
    stats_json_matches_golden(&BMD_1080P60);
}

#[test]
fn stats_json_matches_golden_720p60() {
    stats_json_matches_golden(&BMD_720P60);
}

#[test]
fn dump_bar_colors_are_pixel_correct_1080p60() {
    dump_bar_colors_are_pixel_correct(&BMD_1080P60);
}

#[test]
fn dump_bar_colors_are_pixel_correct_720p60() {
    dump_bar_colors_are_pixel_correct(&BMD_720P60);
}

#[test]
fn sdp_agrees_with_pcap_1080p60() {
    sdp_agrees_with_pcap(&BMD_1080P60);
}

#[test]
fn sdp_agrees_with_pcap_720p60() {
    sdp_agrees_with_pcap(&BMD_720P60);
}
