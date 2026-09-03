//! Self-interop: `lunalux-pattern` sending to `lunalux-probe live` over
//! loopback — the goal doc's acceptance criterion ("Pattern → Probe/our
//! receiver on loopback ... shows pixel-perfect, loss-free frames"),
//! exercised as two real subprocesses talking over a real UDP socket,
//! rather than through either tool's internals.
//!
//! `probe live` binds and joins first (synced on its own "probe live:
//! joined" stderr line, the same handshake `lunalux-probe`'s own
//! `tests/live_self_test.rs` uses), then `lunalux-pattern` starts sending
//! — so nothing is ever sent to a socket that doesn't exist yet.
//!
//! `lunalux-pattern` is given a longer `--duration` than `probe live` and
//! is still transmitting when `probe live`'s deadline lands, exactly like
//! a real hardware source that never stops on its own — the M2-05
//! teardown scenario `lunalux-probe`'s own tests already cover, so a
//! `frames_damaged_at_teardown` of at most one is expected and not a
//! failure; real loss (`frames_damaged`, `packets_lost`, `loss_events`) is
//! what this test actually polices.

use std::io::{BufRead, BufReader, Read as _};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use lunalux_net::list_interfaces;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const RATE: u32 = 30;

fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// `lunalux-probe` is a sibling *binary* crate (no library target), so it
/// cannot be named in `[dev-dependencies]` to get a `CARGO_BIN_EXE_*` var
/// the way same-package tests do (see `lunalux-probe`'s own
/// `tests/live_self_test.rs`). Its binary lands next to this test
/// binary's own executable whenever both are built in the same `cargo
/// test` invocation — true for a workspace-level `cargo test`, which is
/// what `../lunalux-meta/interfaces/conventions.md` and CI run — so it's
/// found relative to `std::env::current_exe()` instead.
fn probe_bin() -> PathBuf {
    let mut path = std::env::current_exe().expect("this test binary's own path");
    path.pop(); // drop the test binary's file name
    if path.ends_with("deps") {
        path.pop();
    }
    path.push(format!("lunalux-probe{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "{} not found — build the workspace (`cargo build` or `cargo test` \
         with no -p) so lunalux-probe exists alongside lunalux-pattern",
        path.display()
    );
    path
}

fn free_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .expect("bind probe port")
        .local_addr()
        .expect("bound socket has an address")
        .port()
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Pulls one field's `u64` value out of one `probe live --json` line — no
/// `serde` in this workspace's tools (conventions.md's "build our own"
/// preference), and safe here because `cmd_live::render_json`'s exact
/// shape is what `lunalux-probe`'s own tests already pin.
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

/// Starts `probe live` in manual mode and waits for its "joined" line on
/// stderr, so its socket is bound before the caller sends anything.
fn spawn_probe_live(port: u16, duration_secs: f64, interval_secs: f64) -> Child {
    let mut child = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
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
            &interval_secs.to_string(),
            "--duration",
            &duration_secs.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe live");

    let mut stderr = BufReader::new(child.stderr.take().expect("stderr piped"));
    let mut line = String::new();
    loop {
        line.clear();
        let n = stderr.read_line(&mut line).expect("read probe stderr");
        assert!(n > 0, "probe live exited before joining its socket");
        if line.contains("probe live: joined") {
            break;
        }
    }
    // Keep reading to EOF on a thread, and do not let this reader drop
    // here. `probe live` writes three more startup lines after "joined"
    // (receive path, path note, thread policy), and dropping the pipe's
    // read end makes the next `eprintln!` fail with EPIPE — which in Rust
    // is a panic, so the child dies with exit code 101 having printed no
    // statistics at all, and this test fails as "expected multiple
    // periodic stats lines, got:" with nothing after it.
    //
    // It is a race, which is why it was not noticed sooner: the
    // `BufReader`'s 8 KiB buffer usually swallows all four lines in the
    // first `read`, and only when the child is slow enough between two of
    // them does the parent get to close first. Anything that loads the
    // machine — another test binary putting a flow on loopback, which
    // `cargo test --workspace` does — makes it reachable. Forwarding the
    // rest rather than discarding it means a future failure comes with the
    // child's own explanation attached.
    std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = stderr.read_to_string(&mut rest);
        for line in rest.lines().filter(|l| !l.trim().is_empty()) {
            eprintln!("  [probe] {line}");
        }
    });
    child
}

fn run(pattern_command: &str, duration_secs: f64) {
    let dir = scratch_dir("self_interop");
    let port = free_port();
    let sdp_path = dir.join(format!("{pattern_command}.sdp"));

    let mut probe = spawn_probe_live(port, duration_secs, 0.5);

    // Outlives probe's own deadline, like a real source that never stops
    // on its own — see the module docs on why that's the scenario worth
    // testing.
    let mut sender = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            pattern_command,
            "--size",
            &format!("{WIDTH}x{HEIGHT}"),
            "--rate",
            &RATE.to_string(),
            "--dest",
            &format!("127.0.0.1:{port}"),
            "--sdp-out",
            sdp_path.to_str().unwrap(),
            "--duration",
            &(duration_secs + 5.0).to_string(),
            "--interval",
            "0.5",
            "--moving",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lunalux-pattern");

    let mut stdout = String::new();
    probe
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_string(&mut stdout)
        .expect("read probe stdout to EOF (process exit)");
    let status = probe.wait().expect("probe live exits");

    // Pattern is still sending (it outlives probe's deadline on purpose);
    // stop it rather than wait for its own longer duration to expire.
    let _ = sender.kill();
    let _ = sender.wait();

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        lines.len() >= 2,
        "expected multiple periodic stats lines, got:\n{stdout}"
    );
    let last = *lines.last().expect("at least one stats line");

    assert!(
        json_u64(last, "frames_completed") > 0,
        "expected at least one complete frame:\n{stdout}"
    );
    assert_eq!(json_u64(last, "frames_damaged"), 0, "{stdout}");
    assert!(
        json_u64(last, "frames_damaged_at_teardown") <= 1,
        "at most one frame can be in flight at teardown:\n{stdout}"
    );
    assert_eq!(json_u64(last, "packets_lost"), 0, "{stdout}");
    assert_eq!(json_u64(last, "loss_events"), 0, "{stdout}");
    assert_eq!(json_u64(last, "sequence_resyncs"), 0, "{stdout}");
    assert_eq!(json_u64(last, "parse_errors_rtp"), 0, "{stdout}");
    assert_eq!(json_u64(last, "parse_errors_srd"), 0, "{stdout}");
    assert_eq!(json_u64(last, "placement_errors"), 0, "{stdout}");
    assert_eq!(json_u64(last, "frames_dropped_no_buffer"), 0, "{stdout}");
    assert!(
        status.success(),
        "probe live should exit clean when nothing unexplained dropped:\n{stdout}"
    );
}

/// An interface this host can multicast to itself on. `None` skips the
/// multicast test rather than failing it — the same accommodation
/// `lunalux-net`'s own `tests/loopback_tx.rs::multicast_loopback` makes for
/// hosts whose loopback interface doesn't carry multicast.
fn multicast_loopback_interface() -> Option<lunalux_net::Interface> {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback && i.is_usable_for_multicast() && !i.ipv4.is_empty())
}

/// The gap M4-02 left open and this brief closes by construction: every
/// other self-interop test here sends to unicast loopback, so
/// `IP_MULTICAST_IF`/`TTL`/`LOOP` and a real group join go untouched. This
/// sends `bars` to a real multicast group, joined by a real `probe live`,
/// over an interface known to loop multicast back to this host
/// (`--multicast-loop` is off by default in `SenderConfig`, so it's asked
/// for explicitly here — the same thing `lunalux-net`'s own multicast test
/// does at the socket layer).
#[test]
#[ignore = "asserts zero packets_lost over several seconds of real, paced \
            multicast loopback traffic; a scheduler hiccup on a loaded or \
            virtualized host can cost a kernel-level drop the receive code \
            never sees, the same risk rx_throughput.rs's own \"gentle rate\" \
            tests are written to avoid asserting"]
fn multicast_bars_reaches_a_joined_receiver_on_loopback() {
    let Some(interface) = multicast_loopback_interface() else {
        eprintln!("SKIP: no loopback interface carries multicast on this host");
        return;
    };
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 100, 42, 30);
    let port = free_port();
    let dir = scratch_dir("self_interop_multicast");
    let sdp_path = dir.join("bars_multicast.sdp");
    let duration_secs = 3.0;

    let mut probe = Command::new(probe_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "live",
            "--addr",
            &GROUP.to_string(),
            "--port",
            &port.to_string(),
            "--width",
            &WIDTH.to_string(),
            "--height",
            &HEIGHT.to_string(),
            "--iface",
            &interface.name,
            "--json",
            "--interval",
            "0.5",
            "--duration",
            &duration_secs.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn probe live");

    let mut stderr = BufReader::new(probe.stderr.take().expect("stderr piped"));
    let mut line = String::new();
    loop {
        line.clear();
        let n = stderr.read_line(&mut line).expect("read probe stderr");
        assert!(n > 0, "probe live exited before joining its socket");
        if line.contains("probe live: joined") {
            break;
        }
    }

    let mut sender = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "bars",
            "--size",
            &format!("{WIDTH}x{HEIGHT}"),
            "--rate",
            &RATE.to_string(),
            "--dest",
            &format!("{GROUP}:{port}"),
            "--sdp-out",
            sdp_path.to_str().unwrap(),
            "--iface",
            &interface.name,
            "--multicast-loop",
            "--duration",
            &(duration_secs + 5.0).to_string(),
            "--interval",
            "0.5",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lunalux-pattern");

    let mut stdout = String::new();
    probe
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_string(&mut stdout)
        .expect("read probe stdout to EOF (process exit)");
    let status = probe.wait().expect("probe live exits");
    let _ = sender.kill();
    let _ = sender.wait();

    let generated_sdp = std::fs::read_to_string(&sdp_path).expect("pattern wrote its SDP");
    assert!(
        generated_sdp.contains(&format!("c=IN IP4 {GROUP}")),
        "generated SDP should declare the multicast group:\n{generated_sdp}"
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert!(
        lines.len() >= 2,
        "expected multiple periodic stats lines, got:\n{stdout}"
    );
    let last = *lines.last().expect("at least one stats line");

    assert!(
        json_u64(last, "frames_completed") > 0,
        "expected at least one complete frame over multicast:\n{stdout}"
    );
    assert_eq!(json_u64(last, "frames_damaged"), 0, "{stdout}");
    assert_eq!(json_u64(last, "packets_lost"), 0, "{stdout}");
    assert_eq!(json_u64(last, "loss_events"), 0, "{stdout}");
    assert!(
        status.success(),
        "probe live should exit clean over multicast:\n{stdout}"
    );
}

#[test]
#[ignore = "asserts zero packets_lost over several seconds of real, paced \
            loopback traffic; a scheduler hiccup on a loaded or \
            virtualized host can cost a kernel-level drop the receive code \
            never sees, the same risk rx_throughput.rs's own \"gentle rate\" \
            tests are written to avoid asserting"]
fn bars_over_loopback_is_clean() {
    run("bars", 3.0);
}

#[test]
#[ignore = "asserts zero packets_lost over several seconds of real, paced \
            loopback traffic; a scheduler hiccup on a loaded or \
            virtualized host can cost a kernel-level drop the receive code \
            never sees, the same risk rx_throughput.rs's own \"gentle rate\" \
            tests are written to avoid asserting"]
fn gradient_with_counter_over_loopback_is_clean() {
    run("gradient", 3.0);
}

/// The scrolling grid on the wire (G-01). Worth its own case rather than
/// leaving the pattern to the unit tests: the grid is the first generator
/// whose frames differ from one another by construction, so every frame
/// this sends is fresh content through the packetizer, and a scroll that
/// composed a frame wrongly would show up here as a damaged one rather
/// than as a picture nobody looked at.
#[test]
#[ignore = "asserts zero packets_lost over several seconds of real, paced \
            loopback traffic; a scheduler hiccup on a loaded or \
            virtualized host can cost a kernel-level drop the receive code \
            never sees, the same risk rx_throughput.rs's own \"gentle rate\" \
            tests are written to avoid asserting"]
fn scrolling_grid_over_loopback_is_clean() {
    run("grid", 3.0);
}

/// G-01's acceptance run: 30 seconds of the scrolling grid, checked for
/// damage and loss the same way the static patterns are. Inside the
/// project's 45 s bench cap; not run by default.
#[test]
#[ignore = "30s scrolling-grid acceptance run; invoke explicitly"]
fn scrolling_grid_over_loopback_is_clean_for_30_seconds() {
    run("grid", 30.0);
}

/// The brief's acceptance run: 45 seconds, the project's bench-run cap
/// (`../lunalux-meta` policy — never run longer without the owner's
/// explicit go-ahead). Not run by default; invoke explicitly with
/// `cargo test -p lunalux-pattern --test self_interop -- --ignored`.
#[test]
#[ignore = "45s self-interop acceptance run; invoke explicitly"]
fn bars_over_loopback_is_clean_for_45_seconds() {
    run("bars", 45.0);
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
