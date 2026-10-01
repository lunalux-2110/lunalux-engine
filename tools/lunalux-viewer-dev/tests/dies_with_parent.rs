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

//!
//! The platforms `parent_watch` has a watch on — `kqueue`, and Linux's
//! pidfd since MV-27. Off them the watch is a documented no-op and these
//! tests would assert a feature the binary does not have there (T-02 /
//! the first-ever ubuntu test run, 2026-09-15).
#![cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]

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

/// Like [`wait_until_exited`], but keeps the status: *how* a process left
/// is the whole question here.
///
/// The parent-watch path exits `1`. A panic on the way to it leaves `101`
/// (or a signal), and a process that only died because some *other*
/// thread of it fell over on the same broken pipe would look like a pass
/// to a test that asked no more than "is it gone" — which is exactly how
/// P-07's defect hid behind a green suite.
fn exit_status_within(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The status the parent-watch path leaves: `hard_exit(1)`.
const FOLLOWED_ITS_PARENT_DOWN: i32 = 1;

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

/// The parent Bench actually is: one that *reads* its child's stderr.
///
/// `launcher.rs` gives every process it starts a piped stderr and drains
/// it on a thread of its own, so a dying Bench does two things at once —
/// the pid the child is watching goes away, and the read end of that pipe
/// closes. `cat` here is both: its stdin is the viewer's stderr, so one
/// `kill -9` reproduces the pair exactly. Its stdout is a file, so the
/// headless skip above can still read why a viewer that never came up
/// never came up.
///
/// P-07: this is the case the viewer could not survive, and the reason
/// the test above passed for months against a parent watch that did not
/// work. `Stdio::null()` never fails a write; a pipe whose reader has
/// died fails every one, `eprintln!` panics on that failure, and the
/// panic unwound the watcher thread one line before its exit. What was
/// left was R-35's ghost: orphaned onto launchd, burning a core, with a
/// `--watch-parent` on its command line naming nothing.
#[test]
fn a_viewer_exits_even_when_its_stderr_died_with_its_parent() {
    let stderr_log = std::env::temp_dir().join(format!(
        "viewer-dev-dies-with-piped-stderr-{}.log",
        std::process::id()
    ));
    let mut parent = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&stderr_log).expect("somewhere to keep the viewer's say"))
        .spawn()
        .expect("spawn a stand-in parent that reads its child's stderr");
    let parent_pid = parent.id();
    let sink = parent.stdin.take().expect("cat's stdin is the pipe");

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
        .stderr(Stdio::from(sink))
        .spawn()
        .expect("spawn viewer-dev");
    let child_pid = child.id();

    // Wait for the viewer to say it is *rendering*, not merely for a
    // stretch of wall clock: a debug build on a busy machine can still be
    // starting up 800 ms in, and killing its parent then tests the
    // startup path rather than the watch. `cat` copies straight through
    // (measured at 0.2 s), so this file is a live view of what the viewer
    // has said so far.
    let mut came_up = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&stderr_log)
            .unwrap_or_default()
            .contains("rendering on")
        {
            came_up = true;
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let _ = parent.kill(); // takes the parent and the pipe's reader together
    let _ = parent.wait();

    if !came_up {
        // Same headless allowance as the test above, read from the file
        // `cat` was copying the viewer's stderr into.
        let said = std::fs::read_to_string(&stderr_log).unwrap_or_default();
        let _ = std::fs::remove_file(&stderr_log);
        let no_environment = [
            "creating the event loop",
            "creating the window",
            "creating a surface for the window",
            "no wgpu adapter available",
        ]
        .iter()
        .any(|needle| said.contains(needle));
        assert!(
            no_environment,
            "viewer-dev exited before the parent-kill for a reason other than \"no \
             display/GPU\", so this test proved nothing about --watch-parent:\n{said}"
        );
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("SKIPPING: no display or GPU adapter in this environment:\n{said}");
        return;
    }

    let status = exit_status_within(&mut child, Duration::from_secs(10));

    let _ = child.kill();
    let _ = child.wait();
    let said = std::fs::read_to_string(&stderr_log).unwrap_or_default();
    let _ = std::fs::remove_file(&stderr_log);

    let Some(status) = status else {
        panic!(
            "viewer-dev (pid {child_pid}) was still running 10s after its watched parent (pid \
             {parent_pid}) was killed holding the other end of its stderr"
        );
    };
    assert_eq!(
        status.code(),
        Some(FOLLOWED_ITS_PARENT_DOWN),
        "the viewer did leave, but not through the parent watch ({status}) — a panic on the \
         broken pipe can take this process down by accident, which proves nothing about \
         --watch-parent. What it managed to say first:\n{said}"
    );
}
