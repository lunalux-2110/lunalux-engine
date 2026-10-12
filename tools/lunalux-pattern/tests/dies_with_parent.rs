//! P-03's acceptance criterion, automated: "kill -9 the bench, children
//! exit within seconds." `lunalux-bench` itself is the real parent in
//! production (`launcher.rs` appends `--watch-parent <bench's own pid>`
//! to every process it spawns), but the mechanism only cares about the
//! pid, so a stand-in process here proves the same thing without needing
//! a running Bench.
//!
//! The platforms `parent_watch` has a watch on — `kqueue`, and Linux's
//! pidfd since P-08. Off them the watch is a documented no-op (T-02 made
//! that structural), so these tests would assert a feature the binary
//! honestly does not have there. First proven the hard way on the
//! first-ever ubuntu test run, 2026-09-15.
#![cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]

use lunalux_ports::free_port;
use std::net::UdpSocket;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{until, Hosted};

fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// A settings path that is deliberately not there — see the identical
/// helper in `tests/self_interop.rs` for why every LunaLux tool this test
/// starts is pointed at one.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

/// Polls `child` with the non-blocking `try_wait` (which also reaps it)
/// every 100 ms and returns whether it had exited within `timeout`.
///
/// Deliberately not `kill(pid, 0)`: this test process is the real OS
/// parent of `child`, so an exited-but-unreaped `child` is a zombie —
/// still a valid pid as far as `kill(pid, 0)` is concerned, which would
/// read as "still running" right up until something calls `wait` on it.
/// `try_wait` is that `wait`, so it is the only check here that cannot
/// paper over the exact bug this test exists to catch.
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

fn spawn_pattern(dest: &str, sdp_path: &std::path::Path, watch_parent: u32) -> Child {
    spawn_pattern_reporting_to(dest, sdp_path, watch_parent, Stdio::null())
}

/// The same sender, with its stderr pointed wherever the caller says.
///
/// Where stderr goes turns out to matter (P-07): a write that *fails* is
/// a panic, and a panic on the parent-watch thread is a sender that
/// outlives its parent. `Stdio::null()` can never fail one, which is
/// exactly why the two tests above passed against a broken parent watch.
fn spawn_pattern_reporting_to(
    dest: &str,
    sdp_path: &std::path::Path,
    watch_parent: u32,
    stderr: Stdio,
) -> Child {
    Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args([
            "bars",
            "--size",
            "64x36",
            "--rate",
            "30",
            "--dest",
            dest,
            "--sdp-out",
            sdp_path.to_str().unwrap(),
            "--duration",
            "20",
            // Not on anybody's node: a test is not a source (UI-04).
            "--no-nmos",
            "--watch-parent",
            &watch_parent.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn lunalux-pattern")
}

/// The parent Bench actually is: one that *reads* its child's stderr.
///
/// `launcher.rs` gives every process it starts a piped stderr and drains
/// it on a thread of its own, so a dying Bench does two things at once —
/// the pid the child is watching goes away, and the read end of that pipe
/// closes. `cat` here is both: its stdin is the sender's stderr, so one
/// `kill -9` reproduces the pair exactly.
///
/// P-07: this is the case the sender could not survive. The watcher
/// thread's `eprintln!` panicked on the `EPIPE`, and the panic unwound it
/// one line before the exit it was on its way to.
#[test]
fn a_sender_exits_even_when_its_stderr_died_with_its_parent() {
    let mut parent = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn a stand-in parent that reads its child's stderr");
    let parent_pid = parent.id();
    let sink = parent.stdin.take().expect("cat's stdin is the pipe");

    let dest = format!("127.0.0.1:{}", free_port());
    let sdp_path = std::env::temp_dir().join(format!(
        "lunalux-pattern-dies-with-piped-stderr-{}.sdp",
        std::process::id()
    ));
    let mut child = spawn_pattern_reporting_to(&dest, &sdp_path, parent_pid, Stdio::from(sink));
    let child_pid = child.id();

    std::thread::sleep(Duration::from_millis(500));
    assert!(
        matches!(child.try_wait(), Ok(None)),
        "the sender (pid {child_pid}) exited on its own before the test even began"
    );

    let _ = parent.kill(); // takes the parent and the pipe's reader together
    let _ = parent.wait();

    let status = exit_status_within(&mut child, Duration::from_secs(10));

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&sdp_path);

    let Some(status) = status else {
        panic!(
            "lunalux-pattern (pid {child_pid}) was still running 10s after its watched parent \
             (pid {parent_pid}) was killed holding the other end of its stderr"
        );
    };
    assert_eq!(
        status.code(),
        Some(FOLLOWED_ITS_PARENT_DOWN),
        "the sender did leave, but not through the parent watch ({status}) — a panic on the \
         broken pipe can take this process down by accident, which proves nothing about \
         --watch-parent"
    );
}

#[test]
fn a_sender_exits_soon_after_its_watched_parent_is_killed() {
    // Stands in for `lunalux-bench`: this test's own "parent" pid is what
    // `--watch-parent` is pointed at, and `kill -9`ing it is exactly the
    // acceptance test's own words — a crash, not a graceful quit that
    // could instead just tell the child to stop.
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in parent process");
    let parent_pid = parent.id();

    let dest = format!("127.0.0.1:{}", free_port());
    let sdp_path = std::env::temp_dir().join(format!(
        "lunalux-pattern-dies-with-parent-{}.sdp",
        std::process::id()
    ));
    let mut child = spawn_pattern(&dest, &sdp_path, parent_pid);
    let child_pid = child.id();

    // Give the watcher thread time to register its kqueue watch before the
    // parent disappears — otherwise this is a race against the sender's
    // own startup, not against the mechanism under test.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        matches!(child.try_wait(), Ok(None)),
        "the sender (pid {child_pid}) exited on its own before the test even began"
    );

    let _ = parent.kill(); // SIGKILL — a crash, not a quit
    let _ = parent.wait();

    let exited = wait_until_exited(&mut child, Duration::from_secs(10));

    // Clean up either way, then assert — a failed assertion must not also
    // leave the very process this test is about to complain about still
    // running.
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&sdp_path);

    assert!(
        exited,
        "lunalux-pattern (pid {child_pid}) was still running 10s after its watched parent \
         (pid {parent_pid}) was killed"
    );
}

/// The registration itself has to refuse to sit forever watching nothing:
/// a pid that is already gone by the time `--watch-parent` runs must not
/// leave the process waiting on an event that can never come.
#[test]
fn a_sender_given_an_already_dead_parent_pid_exits_immediately() {
    // A pid this test never spawned and macOS's default `kern.maxproc`
    // (99998) guarantees is not in use — safer than spawning a real
    // process and reusing its pid after reaping it, which risks exactly
    // the race a live system can hand that same number straight back out
    // to something else before this test gets to look at it.
    const DEFINITELY_UNUSED_PID: u32 = 999_999;

    let dest = format!("127.0.0.1:{}", free_port());
    let sdp_path = std::env::temp_dir().join(format!(
        "lunalux-pattern-dead-parent-{}.sdp",
        std::process::id()
    ));
    let mut child = spawn_pattern(&dest, &sdp_path, DEFINITELY_UNUSED_PID);
    let child_pid = child.id();

    let exited = wait_until_exited(&mut child, Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&sdp_path);

    assert!(
        exited,
        "lunalux-pattern (pid {child_pid}) did not exit after being told to watch pid \
         {DEFINITELY_UNUSED_PID}, which was never running"
    );
}

/// How long an advertised pattern has, from its parent's death, to be off
/// the node and silent (P-08). `stop_signal::DEADLINE` is the same two
/// seconds: a stop that takes longer is ended by force.
const OFF_AND_QUIET_WITHIN: Duration = Duration::from_secs(2);

/// An advertised pattern watching `parent`, sending to `receiver`, with
/// its output wherever the caller says. On `host`'s node as `label`.
fn spawn_advertised(
    host: &Hosted,
    label: &str,
    receiver: &UdpSocket,
    parent: u32,
    stdout: Stdio,
    stderr: Stdio,
) -> Child {
    Command::new(pattern_bin())
        .env("LUNALUX_CONFIG", no_settings_file())
        .args(["bars", "--size", "64x36", "--rate", "30"])
        .args(["--dest", &receiver.local_addr().unwrap().to_string()])
        .args(["--sdp-out", "-", "--label", label])
        .args(["--node-service-port", &host.port.to_string()])
        .args(["--duration", "30", "--overlay", "off"])
        .args(["--watch-parent", &parent.to_string()])
        // A stats line every frame rather than every second, so a print
        // to a dead pipe anywhere near the stop is as likely as it can be.
        .args(["--interval", "0.001"])
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .expect("spawn lunalux-pattern")
}

/// Kills `parent`, then answers how long `child` took to exit, and how.
/// `None` if it was still running ten seconds later.
fn kill_and_time(
    parent: &mut Child,
    child: &mut Child,
) -> Option<(Duration, std::process::ExitStatus)> {
    let killed = Instant::now();
    let _ = parent.kill(); // SIGKILL — a crash, not a quit
    let _ = parent.wait();
    let status = exit_status_within(child, Duration::from_secs(10));
    let took = killed.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    status.map(|status| (took, status))
}

/// Whether anything arrives on `receiver` within `window`.
fn hears_anything(receiver: &UdpSocket, window: Duration) -> bool {
    receiver.set_read_timeout(Some(window)).unwrap();
    let mut buffer = [0u8; 2048];
    receiver.recv(&mut buffer).is_ok()
}

/// What `kill_and_time` came to, checked the same way by both tests below:
/// a clean stop within two seconds, off the node, nothing on the wire.
fn assert_off_and_quiet(
    host: &Hosted,
    label: &str,
    receiver: &UdpSocket,
    outcome: Option<(Duration, std::process::ExitStatus)>,
) {
    let Some((took, status)) = outcome else {
        panic!("the advertised pattern was still running 10 s after its parent was killed");
    };
    assert!(
        status.success(),
        "the pattern left, but not through its clean stop ({status}) — a stop that leaves \
         the node exits 0"
    );
    assert!(
        took <= OFF_AND_QUIET_WITHIN,
        "the pattern took {took:?} to stop after its parent died"
    );
    assert!(
        host.sender(label).is_none(),
        "the pattern exited still on the node — a controller would read it as sending for a \
         lease after it went quiet"
    );
    // Drain whatever was already queued, then listen: an exited process
    // sends nothing, and this is the check that it did exit rather than
    // leave a thread of itself behind.
    receiver.set_nonblocking(true).unwrap();
    let mut buffer = [0u8; 2048];
    while receiver.recv(&mut buffer).is_ok() {}
    receiver.set_nonblocking(false).unwrap();
    assert!(
        !hears_anything(receiver, Duration::from_millis(300)),
        "packets still arriving after the pattern stopped"
    );
}

/// P-08: an advertised pattern — one on the machine's node — follows its
/// parent down by its clean stop, not `_exit`. `_exit` would leave it on
/// the node claiming to send for a lease after it went quiet.
#[test]
fn an_advertised_sender_leaves_the_node_and_goes_quiet_when_its_parent_dies() {
    let host = Hosted::start();
    let label = "Follows its parent";
    let receiver = UdpSocket::bind("127.0.0.1:0").expect("a receiver");
    let mut parent = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a stand-in parent process");
    let mut child = spawn_advertised(
        &host,
        label,
        &receiver,
        parent.id(),
        Stdio::null(),
        Stdio::null(),
    );

    until("the pattern to appear on the node", || {
        host.sender(&format!("Rack 3 Mac · {label}")).is_some()
    });
    assert!(
        hears_anything(&receiver, Duration::from_secs(5)),
        "the pattern never sent anything, so going quiet would prove nothing"
    );

    let outcome = kill_and_time(&mut parent, &mut child);
    assert_off_and_quiet(&host, &format!("Rack 3 Mac · {label}"), &receiver, outcome);
}

/// The same, with the parent Bench is: one holding the read end of the
/// pattern's stdout and stderr (`cat` here). A print to that dead pipe is
/// a panic (P-07): the watch's own line must not be one, and nothing the
/// stop does on its way off the node may print.
#[test]
fn an_advertised_sender_leaves_the_node_even_when_its_output_died_with_its_parent() {
    let host = Hosted::start();
    let label = "Output died with its parent";
    let receiver = UdpSocket::bind("127.0.0.1:0").expect("a receiver");
    let mut parent = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn a stand-in parent that reads its child's output");
    let sink = std::os::fd::OwnedFd::from(parent.stdin.take().expect("cat's stdin is the pipe"));
    let stdout = Stdio::from(sink.try_clone().expect("a second handle on the pipe"));
    let mut child = spawn_advertised(
        &host,
        label,
        &receiver,
        parent.id(),
        stdout,
        Stdio::from(sink),
    );

    until("the pattern to appear on the node", || {
        host.sender(&format!("Rack 3 Mac · {label}")).is_some()
    });
    assert!(
        hears_anything(&receiver, Duration::from_secs(5)),
        "the pattern never sent anything, so going quiet would prove nothing"
    );

    let outcome = kill_and_time(&mut parent, &mut child);
    assert_off_and_quiet(&host, &format!("Rack 3 Mac · {label}"), &receiver, outcome);
}
