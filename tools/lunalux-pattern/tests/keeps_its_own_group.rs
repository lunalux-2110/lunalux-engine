//! P-08: a pattern keeps to its own group.
//!
//! MV-28 mixed two streams on one group: a pattern with no `--dest` took
//! the first send group while Settings' "Pattern 1" was sending there on
//! the same machine. Now a pattern asks this machine's engine what its
//! senders use (`GET /api/v1/engine`) and keeps clear of it — or, given a
//! `--dest` that is in use, sends there as asked and says so in one line.
//!
//! The engine here is the test host answering that one route with a
//! document shaped like the real one (`network.rs` `senders_json`).
//! `--sdp-only` is the whole run: the SDP it writes is where a real run
//! with the same flags sends, and nothing goes on the wire.

use std::process::{Command, Output, Stdio};

use serde_json::json;

mod common;
use common::{no_settings_file, pattern_bin, Hosted};

/// Settings' Pattern 1 sending on the first group of the default range,
/// with its sound on the same group, and Pattern 2 switched off on the
/// third.
fn engine_with_pattern_1() -> serde_json::Value {
    json!({
        "label": "Rack 3 Mac",
        "senders": [
            { "id": "1", "name": "Pattern 1", "essence": "video",
              "destination": "239.21.10.1:5004", "sending": true, "kind": "pattern" },
            { "id": "2", "name": "Pattern 1/Audio", "essence": "audio",
              "destination": "239.21.10.1:5006", "sending": true, "kind": "pattern" },
            { "id": "3", "name": "Pattern 2", "essence": "video",
              "destination": "239.21.10.3:5004", "sending": false, "kind": "pattern" },
        ]
    })
}

/// One `--sdp-only` run against the engine on `port`, plus `extra` flags.
fn describe(port: u16, extra: &[&str]) -> Output {
    Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["gradient", "--size", "64x36", "--rate", "30"])
        .args(["--sdp-only", "--sdp-out", "-"])
        .args(["--node-service-port", &port.to_string()])
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .expect("run lunalux-pattern")
}

/// The group the SDP's connection line names.
fn group(output: &Output) -> String {
    let sdp = String::from_utf8_lossy(&output.stdout);
    sdp.lines()
        .find_map(|line| line.strip_prefix("c=IN IP4 "))
        .unwrap_or_else(|| panic!("no connection line in {sdp}"))
        .split('/')
        .next()
        .unwrap()
        .to_string()
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// MV-28's case, the brief's acceptance in miniature: no `--dest` with
/// Pattern 1 on the first group picks the next one, and says which and
/// why.
#[test]
fn no_dest_keeps_out_of_a_group_this_machine_sends_to() {
    let host = Hosted::start();
    host.set_engine(engine_with_pattern_1());
    let output = describe(host.port, &[]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.2", "{}", said(&output));
    let said = said(&output);
    assert!(
        said.contains("sending to 239.21.10.2:5004") && said.contains("Pattern 1"),
        "the pattern should say where it went and what it kept out of: {said}"
    );
}

/// The compressed twin takes the next group: with Pattern 2's group two
/// along, `.2` would put the twin on it, so the pair goes to `.4` and `.5`.
#[test]
fn a_compressed_twin_keeps_out_too() {
    let host = Hosted::start();
    host.set_engine(engine_with_pattern_1());
    let output = describe(host.port, &["--codec", "null"]);
    // `--sdp-only` describes the raw stream; the codec need not load for
    // the choice to be made, and is not asked to (no codec dir here).
    assert_eq!(group(&output), "239.21.10.4", "{}", said(&output));
}

/// A `--dest` in use is sent to as asked — the operator may mean it — with
/// one warning line naming the other sender.
#[test]
fn a_dest_in_use_is_sent_to_as_asked_with_one_warning() {
    let host = Hosted::start();
    host.set_engine(engine_with_pattern_1());
    let output = describe(host.port, &["--dest", "239.21.10.1:5004"]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.1");
    let said = said(&output);
    let warnings: Vec<&str> = said.lines().filter(|l| l.contains("WARNING")).collect();
    assert_eq!(warnings.len(), 1, "one line, not one per sender: {said}");
    assert!(
        warnings[0].contains("Pattern 1") && warnings[0].contains("239.21.10.1"),
        "{said}"
    );
}

/// `--no-nmos` with a `--dest` is how Settings starts its own rows, each
/// already on the node at that group: warning would name the pattern's own
/// row as the other sender.
#[test]
fn a_settings_row_is_not_warned_about_itself() {
    let host = Hosted::start();
    host.set_engine(engine_with_pattern_1());
    let output = describe(host.port, &["--dest", "239.21.10.1:5004", "--no-nmos"]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.1");
    assert!(!said(&output).contains("WARNING"), "{}", said(&output));
}

/// No engine answering: nothing is known and nothing said — the first
/// group, exactly as before P-08.
#[test]
fn with_no_engine_the_first_group_as_before() {
    let host = Hosted::start(); // a node service, but no engine document
    let output = describe(host.port, &[]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.1");
    assert!(!said(&output).contains("in use"), "{}", said(&output));
}
