//! What happens when `viewer-dev` is asked to stop — the two failures this
//! path has actually had, each with a test that would have caught it.
//!
//! **M3-05**: `viewer-dev` aborted on its own shutdown path with `Dropped
//! TexturesDelta with 1 unapplied deltas` — an `epaint` `debug_assert`
//! reached through `draw_rect`, a `nounwind` Objective-C callback
//! boundary, which turned a Rust panic into a `SIGABRT` crash dialog
//! instead of a diagnosable failure.
//!
//! **V-02**: clicking the window's close button hung the app with a
//! beachball. The window thread stopped the render thread by sending
//! `Stop` and joining it; a render thread mid-pass is inside winit's
//! `pre_present_notify`, which is a *synchronous dispatch to the main
//! thread*, so the join was a deadlock rather than a wait. Nothing exited,
//! so the test for it is a deadline, not an exit status.
//!
//! Both are checked by running the built binary end to end rather than by
//! reaching into `app::run` and constructing a window by hand: both bugs
//! were specifically about what happens *around* the window — winit's
//! event loop, its `nounwind` boundary, AppKit's main thread — which only
//! exists for the real binary, not for a call into the library.

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

/// Long enough for the stream to be running and the shutdown path to be
/// reached at least once; short enough to stay well inside the project's
/// 45-second cap on anything that occupies a machine for a measurement.
const DURATION_SECS: &str = "2";

/// How long a run is given to finish before the test declares it hung.
///
/// Generous against [`DURATION_SECS`] plus the seconds a cold GPU device,
/// a window and the first pipelines cost on a loaded machine, and still
/// far inside the project's 45-second cap. Nothing waits this long in the
/// ordinary case: the tests here all exit in about three seconds. It is
/// reached only when a run does not come back at all, which is V-02
/// exactly — and a hung child has to fail the test rather than hang the
/// suite, which is why every run here goes through a deadline instead of
/// `Command::output`.
const PATIENCE: Duration = Duration::from_secs(15);

/// How often to look at a child that has not finished yet. Short against
/// [`PATIENCE`], long enough to cost nothing.
const POLL: Duration = Duration::from_millis(50);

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

/// V-02: the window's own close button. `--close-as-if-clicked` is that
/// click, minus the click — the window thread deciding mid-pass that the
/// run is over, which is what `WindowEvent::CloseRequested` does and what
/// `--duration` (the *render* thread deciding, and reporting that it has
/// already stopped) does not. Before the fix this deadlocked the main
/// thread against the render thread and the process never exited at all;
/// the assertion that matters is therefore [`PATIENCE`] in `run_and_check`
/// rather than the exit status.
#[test]
fn closing_the_window_exits_promptly() {
    run_and_check(&["--synthetic", "--close-as-if-clicked", DURATION_SECS]);
}

/// The same close with the three streams the bench session was running,
/// which is three pacers and three unpackers to release on the way out.
#[test]
fn closing_a_three_stream_window_exits_promptly() {
    run_and_check(&[
        "--synthetic",
        "--streams",
        "3",
        "--close-as-if-clicked",
        DURATION_SECS,
    ]);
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
    let mut child = Command::new(exe)
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawning {exe}: {e}"));

    let Some(status) = wait_for(&mut child, PATIENCE) else {
        // Killed, so the suite is not left with a beachballing window on
        // the machine that ran it.
        let _ = child.kill();
        let stderr = child
            .wait_with_output()
            .map(|out| String::from_utf8_lossy(&out.stderr).into_owned())
            .unwrap_or_default();
        panic!(
            "viewer-dev {args:?} was still running {PATIENCE:?} after it was asked to stop — \
             this is the V-02 shutdown deadlock if it has recurred: the window thread waiting \
             on the render thread, which is waiting on the window thread. Sample the process \
             next time to confirm. stderr so far:\n{stderr}"
        );
    };

    let output = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("collecting the output of {exe}: {e}"));

    if status.success() {
        return;
    }

    // Killed by a signal (SIGABRT and friends) is exactly the class of
    // bug this test exists to catch, on any platform that has a display —
    // never a legitimate "no environment" outcome, so this is always a
    // hard failure.
    #[cfg(unix)]
    if let Some(signal) = status.signal() {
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
        status.code()
    );
}

/// Wait for `child` for at most `patience`, or `None` if it outlasts it.
fn wait_for(child: &mut Child, patience: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + patience;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(e) => panic!("waiting for viewer-dev: {e}"),
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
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
