//! Self-test for `probe live` without hardware: a synthetic ST 2110-20
//! stream, packetized with `st2110-core`'s own [`Packetizer`] (the same
//! path a real sender would drive) and sent over a real loopback UDP
//! socket, with the compiled `probe live` binary joining it exactly as
//! M2-HW-01 will join real hardware. This is the mechanical check the
//! brief asks for: a known-exact stream in, exact counters and a clean
//! exit code out.

use std::io::{BufRead, BufReader, Read as _};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use st2110_core::rtp::{self, RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 4;
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x2110_5e1f;
const FRAME_COUNT: u32 = 5;
const FIRST_TIMESTAMP: u32 = 90_000;
const TICKS_PER_FRAME: u32 = 1500;

/// Chosen so each payload carries exactly one scan row (2 bytes of
/// extended sequence number + a 6-byte SRD header + 160 bytes of row),
/// same budget `lunalux-stream`'s own `tests/live_loopback.rs` uses for
/// this geometry.
const PAYLOAD_BUDGET: usize = 175;

const FRAME_PERIOD: Duration = Duration::from_millis(20);

/// A distinctive frame: every byte derived from the frame number. Content
/// doesn't matter to this test (it checks counters, not pixels — that's
/// `dump_bar_colors_are_pixel_correct` in `tests/oracle_fixtures.rs`), but
/// a fixed pattern keeps `frame_bytes` deterministic across runs.
fn frame_bytes(frame: u32) -> Vec<u8> {
    let len = scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry");
    (0..len)
        .map(|i| (i as u32).wrapping_mul(7).wrapping_add(frame * 31) as u8)
        .collect()
}

/// A port nothing else is using: bind an ephemeral socket, note its port,
/// let it go. A race in principle, unnoticeable in practice — the same
/// trick `lunalux-stream`'s loopback test uses.
fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind probe socket")
        .local_addr()
        .expect("probe socket has an address")
        .port()
}

fn write_sdp(dir: &std::path::Path, port: u16) -> PathBuf {
    let text = format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=live self-test\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP {PAYLOAD_TYPE}\r\n\
         c=IN IP4 127.0.0.1\r\n\
         a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
         a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={WIDTH}; \
         height={HEIGHT}; exactframerate=60\r\n"
    );
    let path = dir.join("live_self_test.sdp");
    std::fs::write(&path, text).expect("write synthetic SDP");
    path
}

/// Packetizes and sends [`FRAME_COUNT`] synthetic frames to `port`, a frame
/// period apart, exactly as a 2110 sender would: one scan row per packet,
/// marker bit on each frame's last packet.
fn send_frames(port: u16) {
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut sequence: u32 = 0;
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];
    for frame in 0..FRAME_COUNT {
        let bytes = frame_bytes(frame);
        let mut packetizer =
            Packetizer::new(WIDTH, HEIGHT, false, &bytes, PAYLOAD_BUDGET).expect("packetizer");
        while let Some(built) = packetizer
            .next_into(sequence, &mut payload)
            .expect("payload fits its budget")
        {
            let header = RtpHeader {
                marker: built.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: sequence as u16,
                timestamp: FIRST_TIMESTAMP + frame * TICKS_PER_FRAME,
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let len = rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                .expect("RTP packet fits");
            sender.send_to(&packet[..len], target).expect("send");
            sequence = sequence.wrapping_add(1);
        }
        std::thread::sleep(FRAME_PERIOD);
    }
}

/// Sends frames back-to-back, forever, until `stop` is set — with a sleep
/// of `FRAME_PERIOD / 5` between *packets* rather than between frames, so a
/// stop landing at an arbitrary instant is very likely to land mid-frame.
/// This is the shape M2-05's live reproduction used: unlike [`send_frames`],
/// which finishes cleanly on a frame boundary before `--duration` expires
/// and so never exercises the teardown flush, a real hardware source never
/// stops on its own.
fn send_frames_until_stopped(port: u16, stop: &Arc<AtomicBool>) {
    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut sequence: u32 = 0;
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];
    let mut frame = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let bytes = frame_bytes(frame);
        let mut packetizer =
            Packetizer::new(WIDTH, HEIGHT, false, &bytes, PAYLOAD_BUDGET).expect("packetizer");
        while let Some(built) = packetizer
            .next_into(sequence, &mut payload)
            .expect("payload fits its budget")
        {
            let header = RtpHeader {
                marker: built.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: sequence as u16,
                timestamp: FIRST_TIMESTAMP.wrapping_add(frame.wrapping_mul(TICKS_PER_FRAME)),
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let len = rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                .expect("RTP packet fits");
            sender.send_to(&packet[..len], target).expect("send");
            sequence = sequence.wrapping_add(1);
            std::thread::sleep(FRAME_PERIOD / 5);
            if stop.load(Ordering::Relaxed) {
                return;
            }
        }
        frame = frame.wrapping_add(1);
    }
}

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-probe")
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Starts `probe live`, waits for its "joined" line on stderr (proof its
/// socket is bound — `Engine::add_receiver` binds before spawning the RX
/// thread, so anything sent after this point queues in the kernel even if
/// the RX thread hasn't reached its first `poll` yet), *then* sends the
/// synthetic stream. Without this handshake the sender can win the race
/// and finish before the socket exists, which a fixed `sleep` only makes
/// less likely, not impossible.
fn run_probe_live_synced(args: &[&str], port: u16) -> (String, bool) {
    run_probe_live_with(args, port, no_settings_file(), None, send_frames)
}

/// [`run_probe_live_synced`] with the two things R-03's ways in need: a
/// settings file (so `--stream <name>` has a library to look in) and text
/// on standard input (so `probe live -` has an SDP to read).
/// `send` is what puts a stream on the wire once the child has joined —
/// [`send_frames`] for the clean one every counter test uses, or something
/// that glitches on purpose (S-01).
fn run_probe_live_with(
    args: &[&str],
    port: u16,
    config: PathBuf,
    stdin_text: Option<&str>,
    send: fn(u16),
) -> (String, bool) {
    let mut child = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", config)
        .args(args)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe live");

    if let Some(text) = stdin_text {
        // Written and closed before the handshake below: `probe live`
        // reads standard input to EOF before it binds anything, so an
        // open pipe here would deadlock the test against the child.
        use std::io::Write as _;
        let mut stdin = child.stdin.take().expect("stdin piped");
        stdin
            .write_all(text.as_bytes())
            .expect("write SDP to stdin");
    }

    let mut stderr = BufReader::new(child.stderr.take().expect("stderr piped"));
    let mut line = String::new();
    loop {
        line.clear();
        let n = stderr.read_line(&mut line).expect("read stderr");
        assert!(n > 0, "probe live exited before joining its socket");
        if line.contains("probe live: joined") {
            break;
        }
    }
    // `probe live` writes to stderr again only when it writes a PNG
    // (unused by this test), so it's safe to stop reading here — no risk
    // of a full stderr pipe blocking the child later.

    send(port);

    let mut stdout_buf = String::new();
    child
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_string(&mut stdout_buf)
        .expect("read stdout to EOF (process exit)");
    let status = child.wait().expect("probe live exits");
    (stdout_buf, status.success())
}

/// Pulls one field's `u64` value out of one `probe live --json` line by
/// searching for `"key":` and reading the digits that follow — no `serde`
/// in this workspace (conventions.md's "build our own" preference), and
/// safe here because `cmd_live::render_json`'s exact shape is what this
/// test pins.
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

#[test]
fn probe_live_reports_exact_counters_and_exits_clean_over_loopback() {
    let dir = scratch_dir("live_self_test");
    let port = free_port();
    let sdp = write_sdp(&dir, port);

    let (stdout, success) = run_probe_live_synced(
        &[
            "live",
            sdp.to_str().unwrap(),
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.0",
        ],
        port,
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        lines.len() >= 2,
        "expected multiple periodic stats lines, got:\n{stdout}"
    );
    let last = *lines.last().expect("at least one stats line");

    assert_eq!(
        json_u64(last, "frames_completed"),
        FRAME_COUNT as u64,
        "{stdout}"
    );
    assert_eq!(json_u64(last, "frames_damaged"), 0, "{stdout}");
    assert_eq!(json_u64(last, "packets_lost"), 0, "{stdout}");
    assert_eq!(json_u64(last, "loss_events"), 0, "{stdout}");
    assert_eq!(json_u64(last, "sequence_resyncs"), 0, "{stdout}");
    assert_eq!(json_u64(last, "parse_errors_rtp"), 0, "{stdout}");
    assert_eq!(json_u64(last, "parse_errors_srd"), 0, "{stdout}");
    assert_eq!(json_u64(last, "placement_errors"), 0, "{stdout}");
    assert_eq!(json_u64(last, "frames_dropped_no_buffer"), 0, "{stdout}");

    assert!(
        success,
        "probe live should exit clean when nothing unexplained dropped:\n{stdout}"
    );
}

/// Manual mode (`--addr/--port/--width/--height`, no SDP file) drives the
/// same session code — this pins that the CLI wiring actually reaches it.
#[test]
fn manual_mode_without_an_sdp_file_also_joins_and_reports() {
    let port = free_port();

    let (stdout, success) = run_probe_live_synced(
        &[
            "live",
            "--addr",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--width",
            &WIDTH.to_string(),
            "--height",
            &HEIGHT.to_string(),
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.0",
        ],
        port,
    );

    let last = stdout
        .lines()
        .rfind(|l| !l.is_empty())
        .expect("at least one stats line");
    assert_eq!(
        json_u64(last, "frames_completed"),
        FRAME_COUNT as u64,
        "{stdout}"
    );
    assert!(success, "{stdout}");
}

/// M2-05's regression test: against a source that is still streaming when
/// `--duration` expires (the normal case with real hardware, which never
/// stops on its own), teardown flushes the frame in flight and delivers it
/// flagged damaged. That is `probe live` ending, not the stream failing, so
/// it must be counted in `frames_damaged_at_teardown` (0 or 1 per session)
/// rather than `frames_damaged`, and must not fail the exit code.
#[test]
fn probe_live_exits_clean_when_teardown_interrupts_a_continuously_sending_source() {
    let dir = scratch_dir("live_self_test_teardown");
    let port = free_port();
    let sdp = write_sdp(&dir, port);

    let mut child = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "live",
            sdp.to_str().unwrap(),
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe live");

    let mut stderr = BufReader::new(child.stderr.take().expect("stderr piped"));
    let mut line = String::new();
    loop {
        line.clear();
        let n = stderr.read_line(&mut line).expect("read stderr");
        assert!(n > 0, "probe live exited before joining its socket");
        if line.contains("probe live: joined") {
            break;
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let sender_thread = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || send_frames_until_stopped(port, &stop))
    };

    // Read to EOF, i.e. until `--duration` elapses and `probe live` exits —
    // the sender above is still going the entire time, exactly as a real,
    // continuously-transmitting source would be.
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_string(&mut stdout)
        .expect("read stdout to EOF (process exit)");
    let status = child.wait().expect("probe live exits");

    // Only stop the sender now that the child (and so the session it hosts)
    // has already torn down: the teardown flush must be caused by `probe
    // live` ending, not by the source going quiet first.
    stop.store(true, Ordering::Relaxed);
    sender_thread.join().expect("sender thread stops cleanly");

    let last = stdout
        .lines()
        .rfind(|l| !l.is_empty())
        .expect("at least one stats line");

    assert_eq!(
        json_u64(last, "frames_damaged"),
        0,
        "a live-caused teardown flush must not land in frames_damaged:\n{stdout}"
    );
    assert!(
        json_u64(last, "frames_damaged_at_teardown") <= 1,
        "at most one frame can be in flight at teardown:\n{stdout}"
    );
    assert!(
        status.success(),
        "probe live should exit clean against a healthy, still-sending source:\n{stdout}"
    );
}

/// A settings path that is deliberately not there, handed to every LunaLux
/// tool this test starts.
///
/// `lunalux-config` reads `$LUNALUX_CONFIG` ahead of the platform
/// location, and `Config::open` never creates a file — so pointing a child
/// process at a path that does not exist gives it the built-in defaults
/// and nothing else. Without it, a developer whose own `config.toml` names
/// a network interface would be running a different test from CI's, which
/// is exactly what the settings crate promises cannot happen.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

// -------------------------------------------- R-03: the three ways in

/// The last `--json` stats line, which is the one printed after the
/// session was stopped and so holds the run's final counters.
fn last_stats_line(stdout: &str) -> &str {
    stdout
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or_else(|| panic!("probe live printed no stats lines at all:\n{stdout}"))
}

/// An SDP an operator has on their clipboard rather than on disk. The
/// stream, the session and the counters are identical to the file case —
/// that is the point of R-03: which form the SDP arrived in must not
/// change what Probe can do with it.
#[test]
fn an_sdp_piped_in_joins_the_same_stream_a_file_would() {
    let dir = scratch_dir("live_stdin");
    let port = free_port();
    let sdp = std::fs::read_to_string(write_sdp(&dir, port)).expect("read the synthetic SDP");

    let (stdout, success) = run_probe_live_with(
        &[
            "live",
            "-",
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.0",
        ],
        port,
        no_settings_file(),
        Some(&sdp),
        send_frames,
    );

    let last = last_stats_line(&stdout);
    assert_eq!(
        json_u64(last, "frames_completed"),
        FRAME_COUNT as u64,
        "{stdout}"
    );
    assert!(
        success,
        "a piped SDP should join as cleanly as a file:\n{stdout}"
    );
}

/// A stream this machine has saved, joined by the name it was saved under
/// — the manual-mode stand-in for asking a registry.
#[test]
fn a_stream_saved_on_this_machine_joins_by_name() {
    let dir = scratch_dir("live_saved_stream");
    let port = free_port();
    let sdp = std::fs::read_to_string(write_sdp(&dir, port)).expect("read the synthetic SDP");

    // A settings file of this test's own, pointing at a streams folder of
    // this test's own: nothing here may read the developer's real one.
    let streams = dir.join("streams");
    std::fs::create_dir_all(&streams).expect("a streams folder");
    std::fs::write(streams.join("Bench camera.sdp"), &sdp).expect("save the stream");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "version = 1\n[streams]\ndirectory = \"{}\"\n",
            streams.display()
        ),
    )
    .expect("write the settings file");

    let (stdout, success) = run_probe_live_with(
        &[
            "live",
            "--stream",
            "Bench camera",
            "--json",
            "--interval",
            "0.2",
            "--duration",
            "1.0",
        ],
        port,
        config,
        None,
        send_frames,
    );

    let last = last_stats_line(&stdout);
    assert_eq!(
        json_u64(last, "frames_completed"),
        FRAME_COUNT as u64,
        "{stdout}"
    );
    assert!(success, "a saved stream should join by name:\n{stdout}");
}

/// A name nobody saved is refused by saying what this machine does have —
/// the house style, and the difference between a dead end and a next step.
#[test]
fn a_stream_name_nobody_saved_is_refused_by_saying_what_is_there() {
    let dir = scratch_dir("live_missing_stream");
    let streams = dir.join("streams");
    std::fs::create_dir_all(&streams).expect("a streams folder");
    std::fs::write(streams.join("Bench camera.sdp"), "v=0\r\n").expect("save a stream");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "version = 1\n[streams]\ndirectory = \"{}\"\n",
            streams.display()
        ),
    )
    .expect("write the settings file");

    let output = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", &config)
        .args(["live", "--stream", "Nothing like it"])
        .output()
        .expect("run probe live");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("Nothing like it"), "{stderr}");
    assert!(
        stderr.contains("Bench camera"),
        "the refusal should say what is saved: {stderr}"
    );
}

// ------------------------------------------------- S-01: a glitch on the wire

/// Frames sent clean before anything goes wrong — enough for the session
/// to finish joining (one clean delivered frame ends it), so the damage
/// that follows is counted as damage and not as the cost of the join.
const S01_CLEAN_FRAMES: u32 = 6;

/// Frames sent with one packet of each deliberately withheld. The
/// sequence number still advances over the hole, which is exactly what
/// makes it read as a lost packet rather than as a shorter frame.
const S01_DAMAGED_FRAMES: u32 = 6;

/// Long enough to cross `lunalux_log::SIGNAL_LOST_AFTER` and be noticed,
/// short enough that this test costs about three seconds.
const S01_SILENCE: Duration = Duration::from_millis(2_600);

/// Frames sent after the silence, from a restarted sequence space.
const S01_RESUMED_FRAMES: u32 = 6;

/// How far the sequence number jumps when the sender "restarts".
///
/// `st2110_core::reassemble::MAX_FORWARD_GAP` is 2^22 packets: past that,
/// the assembler stops believing in the gap and resynchronises instead of
/// charging four million lost packets. A jump of 65 whole 16-bit periods
/// is 65 × 65536 = 4,259,840 — clear of the threshold, and nothing a
/// conformant sender ever does by accident.
///
/// Expressed as a step of the one 32-bit counter rather than as a
/// separate high word: since S-03's hardening the packetizer owns the
/// split, and a restart is a discontinuity in the number, not in one of
/// its halves.
const S01_RESYNC_EXT_JUMP: u32 = 65 << 16;

/// One frame on the wire, optionally with its `withhold`th packet never
/// sent.
fn send_one_frame(
    sock: &UdpSocket,
    target: SocketAddrV4,
    frame: u32,
    sequence: &mut u32,
    withhold: Option<usize>,
) {
    let bytes = frame_bytes(frame);
    let mut packetizer =
        Packetizer::new(WIDTH, HEIGHT, false, &bytes, PAYLOAD_BUDGET).expect("packetizer");
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];
    let mut index = 0usize;
    while let Some(built) = packetizer
        .next_into(*sequence, &mut payload)
        .expect("payload fits its budget")
    {
        let header = RtpHeader {
            marker: built.is_last,
            payload_type: PAYLOAD_TYPE,
            sequence_number: *sequence as u16,
            timestamp: FIRST_TIMESTAMP.wrapping_add(frame.wrapping_mul(TICKS_PER_FRAME)),
            ssrc: SSRC,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let len = rtp::build_into(&mut packet, &header, None, &payload[..built.len])
            .expect("RTP packet fits");
        if withhold != Some(index) {
            sock.send_to(&packet[..len], target).expect("send");
        }
        // Advanced whether or not the datagram went: a hole in the
        // sequence space is the whole point.
        *sequence = sequence.wrapping_add(1);
        index += 1;
    }
}

/// A stream that goes wrong on purpose, in the three ways S-01 says a
/// glitch can look from a receiver: frames arriving with holes in them,
/// the stream stopping altogether, and the sender coming back with its
/// sequence space restarted.
fn send_a_stream_that_glitches(port: u16) {
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let mut sequence: u32 = 0;
    let mut frame = 0u32;

    for _ in 0..S01_CLEAN_FRAMES {
        send_one_frame(&sock, target, frame, &mut sequence, None);
        frame += 1;
        std::thread::sleep(FRAME_PERIOD);
    }
    for _ in 0..S01_DAMAGED_FRAMES {
        // The second of this geometry's four packets: not the first (which
        // would look like joining mid-frame) and not the marker (which
        // would be a frame that never ended).
        send_one_frame(&sock, target, frame, &mut sequence, Some(1));
        frame += 1;
        std::thread::sleep(FRAME_PERIOD);
    }

    std::thread::sleep(S01_SILENCE);

    // The restart itself: one discontinuity, applied once, and the
    // counter runs on contiguously from there exactly as a restarted
    // sender's would.
    sequence = sequence.wrapping_add(S01_RESYNC_EXT_JUMP);
    for _ in 0..S01_RESUMED_FRAMES {
        send_one_frame(&sock, target, frame, &mut sequence, None);
        frame += 1;
        std::thread::sleep(FRAME_PERIOD);
    }
}

/// Every `event` line of one kind out of a run log.
fn log_events<'a>(lines: &'a [String], kind: &str) -> Vec<&'a String> {
    let needle = format!("\"event\":\"{kind}\"");
    lines
        .iter()
        .filter(|l| l.contains("\"kind\":\"event\"") && l.contains(&needle))
        .collect()
}

/// S-01's acceptance, end to end: the compiled binary, a real socket, a
/// stream that glitches on purpose, and a file afterwards that says what
/// happened and when.
///
/// This is the run the brief's worked sentence comes from — "glitch at
/// 14:32:07 → loss event of N packets, gap of M sequence numbers, stream
/// X" — with every part of that sentence read back out of the file here.
#[test]
fn every_kind_of_glitch_lands_in_the_run_log_with_the_moment_it_happened() {
    let dir = scratch_dir("live_glitch_trace");
    let log = dir.join("glitches.jsonl");
    let _ = std::fs::remove_file(&log);
    let port = free_port();
    let sdp = write_sdp(&dir, port);

    let (_stdout, success) = run_probe_live_with(
        &[
            "live",
            sdp.to_str().unwrap(),
            "--json",
            "--interval",
            "0.5",
            "--duration",
            "3.6",
            "--log",
            log.to_str().unwrap(),
        ],
        port,
        no_settings_file(),
        None,
        send_a_stream_that_glitches,
    );
    // Deliberately *not* a clean exit: `probe live`'s exit code reflects
    // whether anything unexplained was dropped, and this run dropped
    // packets on purpose. A zero here would mean the health check had
    // stopped working, which is worth asserting in the same breath.
    assert!(
        !success,
        "probe live called a run with deliberate packet loss clean"
    );

    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap_or_else(|e| panic!("reading {}: {e}", log.display()))
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    let file = lines.join("\n");

    // A damaged frame, carrying the gap that damaged it. The first one is
    // the moment it started; the rest are coalesced, which is the other
    // half of the contract.
    let damaged = log_events(&lines, "frame_damaged");
    assert!(!damaged.is_empty(), "no damage was recorded:\n{file}");
    let first = damaged[0];
    assert!(first.contains("\"subject\":\"live self-test\""), "{first}");
    // Each gap this sender leaves is exactly one packet wide, so the
    // event's own account of the gap is exact — and `through_ext_seq`
    // lands on `at_ext_seq`, which is the arithmetic a reader does when
    // they read "a gap of M sequence numbers from N".
    assert_eq!(json_u64(first, "loss_packets"), 1, "{first}");
    assert_eq!(
        json_u64(first, "through_ext_seq"),
        json_u64(first, "at_ext_seq"),
        "{first}"
    );
    // How *many* frames the first event covers is the scheduler's call,
    // not the design's: a poll that lands between two damaged frames
    // reports one, and a poll that lands after both reports two, folded.
    // What must hold either way is that the packets and the frames agree
    // — one packet withheld per damaged frame is what was sent.
    let frames = json_u64(first, "frames");
    assert!(frames >= 1, "{first}");
    assert_eq!(json_u64(first, "packets_lost"), frames, "{first}");
    assert_eq!(json_u64(first, "loss_events"), frames, "{first}");
    // Stamped to the millisecond, like every line — this is the "when"
    // the whole brief is about.
    assert!(
        first.contains("\"at\":\"20") && first.contains("Z\""),
        "{first}"
    );

    // The stream stopping, and coming back.
    let signal = log_events(&lines, "stream_signal");
    assert_eq!(signal.len(), 2, "expected a lost and a returned:\n{file}");
    assert!(signal[0].contains("\"state\":\"lost\""), "{}", signal[0]);
    assert!(
        json_u64(signal[0], "quiet_ms") >= 2_000,
        "called lost too early: {}",
        signal[0]
    );
    assert!(
        signal[1].contains("\"state\":\"returned\""),
        "{}",
        signal[1]
    );

    // And the restarted sequence space the sender came back with.
    let resync = log_events(&lines, "sequence_resync");
    assert_eq!(resync.len(), 1, "expected one resync:\n{file}");
    assert_eq!(json_u64(resync[0], "resyncs"), 1, "{}", resync[0]);

    // Every tick says what changed since the last one, so a reader can
    // find the interesting second without diffing the file by hand.
    let ticks: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("\"kind\":\"receiver_tick\""))
        .collect();
    assert!(ticks.len() >= 4, "{file}");
    for tick in &ticks {
        assert!(tick.contains("\"delta\":{\"since_ms\":"), "{tick}");
    }
    // At least one second was interesting, and says so in its own delta.
    assert!(
        ticks
            .iter()
            .any(|t| t.split("\"delta\":").nth(1).is_some_and(|d| d
                .contains("\"frames_damaged\":1")
                || d.contains("\"frames_damaged\":2")
                || d.contains("\"frames_damaged\":3")
                || d.contains("\"frames_damaged\":4")
                || d.contains("\"frames_damaged\":5")
                || d.contains("\"frames_damaged\":6"))),
        "no tick's delta carried the damage:\n{file}"
    );

    let _ = std::fs::remove_file(&log);
}
