//! A pattern started from a terminal is a source a controller can route
//! from (UI-04): it registers itself on the machine's node under
//! `<machine>.<label>`, advertises the transport file it really writes,
//! and comes off the node when it stops. `--no-nmos` registers nothing.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP — the
//! shape `lunalux-node-service`'s own `loopback.rs` and the multiviewer's
//! `resend_nmos.rs` use. Bench itself is not started: what is under test is
//! this tool's registration, not Bench's HTTP.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lunalux_ports::free_port;

mod common;
use common::{no_settings_file, pattern_bin, until, Hosted};

/// The AUD-01 signal, started from a terminal with a name, is a source on
/// this machine's node — the half of UI-04 that lets a script-started
/// pattern be patched from Connections instead of by hand.
#[test]
fn a_cli_pattern_is_a_named_source_on_the_node_until_it_stops() {
    let host = Hosted::start();
    let dir = std::env::temp_dir().join(format!("lunalux-ui04-advertise-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sdp_path = dir.join("pattern.sdp");
    let dest = format!("127.0.0.1:{}", free_port());

    let mut child = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["bars", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &dest, "--sdp-out", sdp_path.to_str().unwrap()])
        .args(["--with-tone", "--tone-embed", "--tone-ident"])
        .args(["--label", "Channel ID"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "4", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lunalux-pattern");

    until("the pattern to appear on the node", || {
        host.sender("Rack 3 Mac.Channel ID").is_some()
    });
    let sender = host.sender("Rack 3 Mac.Channel ID").unwrap();
    let advertised = host.transport_file(&sender);
    let written = std::fs::read_to_string(&sdp_path).expect("the pattern wrote its SDP");
    assert_eq!(
        advertised.replace("\r\n", "\n").trim(),
        written.replace("\r\n", "\n").trim(),
        "a controller must be handed the file this sender really wrote"
    );
    // Both essences, in the SDI-embed shape, in the one file.
    assert!(advertised.contains("m=video"), "{advertised}");
    assert!(advertised.contains("m=audio"), "{advertised}");
    assert!(advertised.contains("a=ptime:0.125"), "{advertised}");

    let mut stderr = String::new();
    let status = child.wait().expect("the pattern exits");
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .ok();
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains("routable from Connections as Rack 3 Mac.Channel ID"),
        "the terminal should say what a controller will call it: {stderr}"
    );
    // Stopped is gone: a node advertising a stream nobody is sending is
    // the bench-day lie R-35 ended.
    until("the stopped pattern to leave the node", || {
        host.sender("Rack 3 Mac.Channel ID").is_none()
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// `--no-nmos` is a pattern that sends and is on nobody's node — what
/// Bench's own rows use, since Bench advertises them itself.
#[test]
fn no_nmos_registers_nothing() {
    let host = Hosted::start();
    let status = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["bars", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &format!("127.0.0.1:{}", free_port())])
        .args(["--sdp-out", "-", "--no-nmos"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "1.5", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run lunalux-pattern");
    assert!(status.success());
    assert!(host.senders().is_empty(), "{:?}", host.senders());
}

/// Scripts stop a pattern with `kill` and people with Ctrl-C. Either way it
/// leaves the node at once — not a 30-second lease later, claiming all the
/// while to be sending — and it exits cleanly.
#[test]
fn a_killed_pattern_leaves_the_node_at_once() {
    let host = Hosted::start();
    let mut child = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["grid", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &format!("127.0.0.1:{}", free_port())])
        .args(["--sdp-out", "-", "--label", "Stopped by kill"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "30", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lunalux-pattern");
    until("the pattern to appear on the node", || {
        host.sender("Rack 3 Mac.Stopped by kill").is_some()
    });

    let killed = Instant::now();
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success());
    let exit = child.wait().expect("the pattern exits");
    assert!(exit.success(), "a first SIGTERM is a clean stop: {exit:?}");
    until("the killed pattern to leave the node", || {
        host.sender("Rack 3 Mac.Stopped by kill").is_none()
    });
    assert!(
        killed.elapsed() < Duration::from_secs(5),
        "it left the node {:?} after the kill — a lease's worth, not at once",
        killed.elapsed()
    );
}
