//! P-08, N-29: a pattern keeps to a group of its own.
//!
//! MV-28 mixed two streams on one group: a pattern with no `--dest` took
//! the first send group while Settings' "Pattern 1" was sending there on
//! the same machine. Since N-29 (ADR 0037) a pattern asks this machine's
//! engine, through its node service, for the first free group of the
//! site's pool — free on the whole network, converters included — and says
//! so; given a `--dest` someone has, it sends there as asked and names who.
//!
//! The engine here is the test host's node service with a fake network
//! view (`common::Hosted::set_network`). `--sdp-only` is the whole run: the
//! SDP it writes is where a real run with the same flags sends, and
//! nothing goes on the wire.

use std::process::{Command, Output, Stdio};

mod common;
use common::{no_settings_file, pattern_bin, Hosted};

/// Settings' Pattern 1 on the first group with its sound beside it, a
/// converter's SDI 1 on the second, and the-brain's Pattern 2 (off) on the
/// third.
fn network() -> Hosted {
    let host = Hosted::start();
    host.set_network(&[
        ("239.21.10.1:5004", "Rack 3 Mac · Pattern 1"),
        ("239.21.10.1:5006", "Rack 3 Mac · Pattern 1"),
        ("239.21.10.2:5010", "BMD Unit A · SDI 1"),
        ("239.21.10.3:5004", "the-brain · Pattern 2"),
    ]);
    host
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

/// MV-28's case, the brief's acceptance in miniature: no `--dest` picks
/// the first group nobody on the network has, and says it was checked.
#[test]
fn no_dest_takes_the_first_free_group_on_the_network() {
    let host = network();
    let output = describe(host.port, &[]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.4", "{}", said(&output));
    let said = said(&output);
    assert!(
        said.contains("sending to 239.21.10.4:5004 — free on this network"),
        "the pattern should say where it went and that it was checked: {said}"
    );
}

/// The compressed twin takes the next group: the pair needs two free
/// groups in a row.
#[test]
fn a_compressed_twin_needs_a_free_pair() {
    let host = Hosted::start();
    host.set_network(&[
        ("239.21.10.1:5004", "Rack 3 Mac · Pattern 1"),
        ("239.21.10.3:5004", "the-brain · Pattern 2"),
    ]);
    let output = describe(host.port, &["--codec", "null"]);
    // `--sdp-only` describes the raw stream; the codec need not load for
    // the choice to be made, and is not asked to (no codec dir here).
    assert_eq!(group(&output), "239.21.10.4", "{}", said(&output));
}

/// A `--dest` someone has is sent to as asked — the operator may mean it —
/// with one warning line naming who, even on another port of the group.
#[test]
fn a_dest_in_use_is_sent_to_as_asked_with_one_warning() {
    let host = network();
    let output = describe(host.port, &["--dest", "239.21.10.2:5004"]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.2");
    let said = said(&output);
    let warnings: Vec<&str> = said.lines().filter(|l| l.contains("WARNING")).collect();
    assert_eq!(warnings.len(), 1, "one line: {said}");
    assert!(
        warnings[0].contains("239.21.10.2 is in use by BMD Unit A · SDI 1"),
        "{said}"
    );
}

/// `--no-nmos` with a `--dest` is how Settings starts its own rows, each
/// already on the node at that group: a check would name the pattern's
/// own row as the other sender.
#[test]
fn a_settings_row_is_not_warned_about_itself() {
    let host = network();
    let output = describe(host.port, &["--dest", "239.21.10.1:5004", "--no-nmos"]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.1");
    assert!(!said(&output).contains("WARNING"), "{}", said(&output));
}

/// No network view (a host that cannot see the network): the pool's
/// first group, and the line says nothing was checked.
#[test]
fn with_no_network_view_the_first_group_and_it_says_so() {
    let host = Hosted::start();
    let output = describe(host.port, &[]);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(group(&output), "239.21.10.1");
    assert!(
        said(&output).contains("no group was checked"),
        "{}",
        said(&output)
    );
}
