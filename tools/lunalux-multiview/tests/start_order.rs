//! MV-26: a wall's tiles start after its window has drawn.
//!
//! The window's GPU device and its first pipelines stall every decoder
//! working while they come up — LX-15 measured ~90 ms, then ~37 ms, so 2–3
//! frames dropped per 4K tile on every wall that opened with its tiles
//! already decoding. The wall now opens its window on an empty set and
//! starts its tiles once the first frame is presented.
//!
//! What is checked is the order the wall says things in: the renderer's
//! `rendering on …` before any tile's stream line. A wall that started its
//! tiles first says every stream line before the window exists.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::process::Command;

/// What `lunalux_view::app`'s event loop says when this machine has no
/// display to open a window on (a bare SSH session, the shape
/// `linux-gate.sh` runs in) — as in `termination.rs`, a skip.
const NO_DISPLAY: &str = "creating the event loop";

#[test]
fn a_walls_tiles_start_after_its_window_has_drawn() {
    let output = Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args([
            "--layout",
            "2x2",
            "--synthetic",
            "2",
            "--no-nmos",
            "--duration",
            "2",
        ])
        .env(
            "LUNALUX_CONFIG",
            "/tmp/lunalux-tests-deliberately-absent-settings.toml",
        )
        .output()
        .expect("the multiviewer binary runs");
    let said = String::from_utf8_lossy(&output.stderr);
    if said.contains(NO_DISPLAY) {
        eprintln!("SKIPPED: this machine cannot open a wall window: {said}");
        return;
    }
    assert!(output.status.success(), "{}: {said}", output.status);

    let lines: Vec<&str> = said.lines().collect();
    let rendering = lines
        .iter()
        .position(|line| line.contains("rendering on"))
        .unwrap_or_else(|| panic!("the window never said what it renders on: {said}"));
    let streams: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("synthetic 1920x1080@60 — loopback"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(streams.len(), 2, "both tiles start: {said}");
    assert!(
        streams.iter().all(|&at| at > rendering),
        "a tile started before the window had drawn — its decoding would meet the renderer's GPU \
         start-up: {said}"
    );
}
