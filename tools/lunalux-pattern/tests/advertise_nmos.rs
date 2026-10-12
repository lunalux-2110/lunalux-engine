//! A pattern started from a terminal is a source a controller can route
//! from (UI-04): it registers itself on the machine's node under
//! `<machine> · <label>`, advertises the transport file it really writes,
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

    until("the pattern and its sound to appear on the node", || {
        host.sender("Rack 3 Mac · Channel ID").is_some()
            && host.sender("Rack 3 Mac · Channel ID/Audio").is_some()
    });
    let picture = host.sender("Rack 3 Mac · Channel ID").unwrap();
    let sound = host.sender("Rack 3 Mac · Channel ID/Audio").unwrap();
    let written = std::fs::read_to_string(&sdp_path).expect("the pattern wrote its SDP");
    let (picture_file, sound_file) = (host.transport_file(&picture), host.transport_file(&sound));
    // Both essences, in the SDI-embed shape, in the file it wrote — and
    // each half advertised as a sender of its own (P-10).
    assert!(
        written.contains("m=video") && written.contains("m=audio"),
        "{written}"
    );
    assert!(picture_file.contains("m=video"), "{picture_file}");
    assert!(!picture_file.contains("m=audio"), "{picture_file}");
    assert!(sound_file.contains("m=audio"), "{sound_file}");
    assert!(!sound_file.contains("m=video"), "{sound_file}");
    assert!(sound_file.contains("a=ptime:0.125"), "{sound_file}");
    // Cut from the file it really wrote, nothing rewritten: each half's
    // lines are the written file's.
    for half in [&picture_file, &sound_file] {
        for line in half.lines().map(str::trim).filter(|line| !line.is_empty()) {
            assert!(
                written.lines().any(|w| w.trim() == line),
                "a controller must be handed what this sender really wrote: {line}"
            );
        }
    }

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
        stderr.contains("routable from Connections as Rack 3 Mac · Channel ID"),
        "the terminal should say what a controller will call it: {stderr}"
    );
    // Stopped is gone: a node advertising a stream nobody is sending is
    // the bench-day lie R-35 ended.
    until("the stopped pattern to leave the node", || {
        host.sender("Rack 3 Mac · Channel ID").is_none()
            && host.sender("Rack 3 Mac · Channel ID/Audio").is_none()
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// Bench day 3, finding 4: a terminal pattern with sound, its audio routed
/// to a converter's audio input, and Connections said the route was
/// broken — "ironic since the audio is playing". The input was routed to a
/// *video* sender: the pattern advertised one sender carrying both
/// essences, so its flow was video and an audio input does not take video.
///
/// Now the sound is a sender of its own with an audio flow, in the
/// picture's session (one `o=`), which is how Connections pairs the two
/// and what an audio input takes.
#[test]
fn a_patterns_sound_is_an_audio_sender_of_its_own_in_the_pictures_session() {
    let host = Hosted::start();
    let mut child = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["gradient", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &format!("127.0.0.1:{}", free_port())])
        .args(["--sdp-out", "-", "--with-tone", "--label", "Tone test"])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "30", "--overlay", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lunalux-pattern");
    until("both senders to appear on the node", || {
        host.sender("Rack 3 Mac · Tone test").is_some()
            && host.sender("Rack 3 Mac · Tone test/Audio").is_some()
    });
    let picture = host.sender("Rack 3 Mac · Tone test").unwrap();
    let sound = host.sender("Rack 3 Mac · Tone test/Audio").unwrap();
    assert_eq!(host.flow_format(&picture), "urn:x-nmos:format:video");
    assert_eq!(
        host.flow_format(&sound),
        "urn:x-nmos:format:audio",
        "an audio input routed to the sound is routed to audio"
    );
    assert_eq!(picture["device_id"], sound["device_id"]);
    let origin = |sdp: &str| {
        sdp.lines()
            .find(|line| line.starts_with("o="))
            .map(str::to_string)
    };
    let (picture_file, sound_file) = (host.transport_file(&picture), host.transport_file(&sound));
    assert!(origin(&picture_file).is_some());
    assert_eq!(
        origin(&picture_file),
        origin(&sound_file),
        "one session: what pairs a picture and its sound (N-16)"
    );

    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(child.wait().expect("the pattern exits").success());
    until("both to leave the node", || host.senders().is_empty());
}

/// Bench day 3, finding 7: `gradient` refused to start without `--size`,
/// then without `--rate`, one at a time. Both have defaults now — 1920x1080
/// at 60 — for every pattern.
#[test]
fn a_pattern_needs_no_size_or_rate() {
    for pattern in ["bars", "gradient", "grid", "latency", "sync-test"] {
        let output = Command::new(pattern_bin())
            .env("LUNALUX_CONFIG", no_settings_file())
            .arg(pattern)
            .args([
                "--dest",
                "239.255.42.1:5004",
                "--sdp-only",
                "--sdp-out",
                "-",
            ])
            .args(["--no-nmos"])
            .output()
            .expect("run lunalux-pattern");
        let sdp = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{pattern}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            sdp.contains("width=1920") && sdp.contains("height=1080"),
            "{pattern}: {sdp}"
        );
        assert!(sdp.contains("exactframerate=60"), "{pattern}: {sdp}");
    }
}

/// What really is required is named, every missing piece in one message.
#[test]
fn what_is_still_required_is_named_in_one_message() {
    let output = Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["solid", "--no-nmos"])
        .output()
        .expect("run lunalux-pattern");
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("--color"), "{said}");
    assert!(
        !said.contains("--size") && !said.contains("--rate"),
        "{said}"
    );
    assert_eq!(
        said.matches("error:").count(),
        1,
        "one message, not one per missing argument: {said}"
    );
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
        host.sender("Rack 3 Mac · Stopped by kill").is_some()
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
        host.sender("Rack 3 Mac · Stopped by kill").is_none()
    });
    assert!(
        killed.elapsed() < Duration::from_secs(5),
        "it left the node {:?} after the kill — a lease's worth, not at once",
        killed.elapsed()
    );
}
