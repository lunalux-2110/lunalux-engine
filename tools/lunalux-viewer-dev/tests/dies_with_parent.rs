//! P-03's acceptance criterion, automated: "kill -9 the bench, children
//! exit within seconds." `lunalux-bench` itself is the real parent in
//! production (`launcher.rs` appends `--watch-parent <bench's own pid>`
//! to every process it spawns), but the mechanism only cares about the
//! pid, so a stand-in process here proves the same thing without needing
//! a running Bench. See `tests/shutdown.rs` for the same "no display or
//! GPU adapter" skip this test also has to make on a headless runner —
//! only here it means "exited before the kill" rather than "exited with a
//! bad status", since a process that never came up cannot demonstrate
//! anything about watching a parent.

use std::io::Read as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn viewer_bin() -> &'static str {
    env!("CARGO_BIN_EXE_viewer-dev")
}

/// See `tests/shutdown.rs`'s identical helper for why every LunaLux tool
/// this test starts is pointed at a settings path that does not exist.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

/// Polls `child` with the non-blocking `try_wait` (which also reaps it)
/// every 100 ms and returns whether it had exited within `timeout`.
///
/// Deliberately not a pid-existence check: this test process is the real
/// OS parent of `child`, so an exited-but-unreaped `child` is a zombie —
/// still "there" as far as a raw pid check goes, right up until something
/// calls `wait` on it. `try_wait` is that `wait`.
fn wait_until_exited(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_viewer_exits_soon_after_its_watched_parent_is_killed() {
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in parent process");
    let parent_pid = parent.id();

    let mut child = Command::new(viewer_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "--synthetic",
            "--duration",
            "20",
            "--watch-parent",
            &parent_pid.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn viewer-dev");
    let child_pid = child.id();

    // A grace window for either the window to actually come up, or for
    // `viewer-dev` to decide this machine has no display/GPU adapter and
    // exit on its own — the same "normal state of a headless CI runner"
    // `tests/shutdown.rs` already accommodates. Either way this is not a
    // race against the mechanism under test, only against the viewer's
    // own startup.
    std::thread::sleep(Duration::from_millis(800));
    if matches!(child.try_wait(), Ok(Some(_))) {
        let mut stderr = String::new();
        let _ = child
            .stderr
            .take()
            .expect("stderr piped")
            .read_to_string(&mut stderr);
        let _ = parent.kill();
        let _ = parent.wait();
        let no_environment = [
            "creating the event loop",
            "creating the window",
            "creating a surface for the window",
            "no wgpu adapter available",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        assert!(
            no_environment,
            "viewer-dev exited before the parent-kill for a reason other than \"no \
             display/GPU\", so this test proved nothing about --watch-parent:\n{stderr}"
        );
        eprintln!("SKIPPING: no display or GPU adapter in this environment:\n{stderr}");
        return;
    }

    let _ = parent.kill(); // SIGKILL — a crash, not a quit
    let _ = parent.wait();

    let exited = wait_until_exited(&mut child, Duration::from_secs(10));

    // Clean up either way, then assert.
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        exited,
        "viewer-dev (pid {child_pid}) was still running 10s after its watched parent (pid \
         {parent_pid}) was killed"
    );
}
