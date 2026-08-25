//! Regression test for M3-05: `viewer-dev` aborted on its own shutdown
//! path with `Dropped TexturesDelta with 1 unapplied deltas` — an `epaint`
//! `debug_assert` reached through `draw_rect`, a `nounwind` Objective-C
//! callback boundary, which turned a Rust panic into a `SIGABRT` crash
//! dialog instead of a diagnosable failure.
//!
//! `--synthetic --duration N` is already the reproduction the brief
//! describes: run the built binary end to end and check its exit status,
//! rather than reaching into `app::run` and constructing a window by hand
//! — the crash was specifically about what happens *around* the window
//! (winit's event loop and its `nounwind` boundary), which only exists for
//! the real binary, not for a call into the library.

use std::process::Command;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

/// Long enough for the stream to be running and the shutdown path to be
/// reached at least once; short enough to stay well inside the project's
/// 45-second cap on anything that occupies a machine for a measurement.
const DURATION_SECS: &str = "2";

#[test]
fn synthetic_duration_run_exits_cleanly() {
    run_and_check(&["--synthetic", "--duration", DURATION_SECS]);
}

/// M4-14: three streams in one process, one engine, one window with a
/// grid. Runs the same clean-exit check over the multi-stream wiring,
/// which has three of everything per-stream (session, pacer, unpacker,
/// tile) and one of everything per-window — the arrangement most likely to
/// tear down in the wrong order.
#[test]
fn a_three_stream_synthetic_run_exits_cleanly() {
    run_and_check(&["--synthetic", "--streams", "3", "--duration", DURATION_SECS]);
}

#[test]
fn synthetic_duration_run_with_snapshot_exits_cleanly() {
    let path = std::env::temp_dir().join(format!(
        "viewer-dev-shutdown-test-{}.png",
        std::process::id()
    ));
    run_and_check(&[
        "--synthetic",
        "--duration",
        DURATION_SECS,
        "--snapshot",
        path.to_str().expect("a temp path is valid UTF-8"),
        "--snapshot-after",
        "0.5",
    ]);
    let _ = std::fs::remove_file(&path);
}

/// Run the built `viewer-dev` binary with `args` and assert it exits
/// cleanly, distinguishing an actual crash from a machine that simply has
/// no display or no GPU to open a window on — the normal state of a
/// headless CI runner (see `gpu.rs`'s `GpuError::NoAdapter` docs), which
/// this test must skip rather than fail.
fn run_and_check(args: &[&str]) {
    let exe = env!("CARGO_BIN_EXE_viewer-dev");
    let output = Command::new(exe)
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawning {exe}: {e}"));

    if output.status.success() {
        return;
    }

    // Killed by a signal (SIGABRT and friends) is exactly the class of
    // bug this test exists to catch, on any platform that has a display —
    // never a legitimate "no environment" outcome, so this is always a
    // hard failure.
    #[cfg(unix)]
    if let Some(signal) = output.status.signal() {
        panic!(
            "viewer-dev {args:?} was killed by signal {signal} instead of exiting — this is \
             the M3-05 abort-on-shutdown crash if it has recurred; stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let no_environment = [
        "creating the event loop",
        "creating the window",
        "creating a surface for the window",
        "no wgpu adapter available",
    ]
    .iter()
    .any(|needle| stderr.contains(needle));
    if no_environment {
        eprintln!("SKIPPING: {args:?} — no display or GPU adapter in this environment:\n{stderr}");
        return;
    }

    panic!(
        "viewer-dev {args:?} exited with {:?} instead of success; stderr:\n{stderr}",
        output.status.code()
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
