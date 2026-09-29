//! A pattern stops when it is asked (N-19), whoever started it and
//! whatever it is doing.
//!
//! MV-20 found one of Settings' patterns five hours old, ignoring SIGTERM
//! and SIGINT. The engine holds both for its own clean quit (R-43), and a
//! signal mask survives `exec`, so every process it started had them held.
//! These run the real binary started that way. The advertised run's stop,
//! lease and all, is in `advertise_nmos.rs`, beside the node it needs.

use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_ports::free_port;
use lunalux_ptp_clock::{ClockWriter, PublishedClock};
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// The brief's bound on a stop, from the signal to the process gone.
const STOPPED_WITHIN: Duration = Duration::from_millis(2500);

fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// A settings file that does not exist, so the run takes the defaults and
/// never this machine's own.
fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

/// Spawns `command` the way the engine does: from a thread holding TERM,
/// INT and HUP. Only this thread's mask changes, and it is put back.
fn spawn_with_stops_held(command: &mut Command) -> Child {
    // SAFETY: a set initialised by `sigemptyset` and filled by
    // `sigaddset`; `pthread_sigmask` changes only the calling thread.
    unsafe {
        let mut held: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut held);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut held, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &held, &mut before);
        let child = command.spawn();
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        child.expect("spawn lunalux-pattern")
    }
}

/// Sends `signal`, then waits up to [`STOPPED_WITHIN`] for the process to
/// be gone. A process still there is killed, so a failing test leaves
/// nothing sending behind it.
fn stop(child: &mut Child, signal: libc::c_int, what: &str) -> ExitStatus {
    // SAFETY: a signal to a child this test started and has not reaped.
    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
    let asked = Instant::now();
    while asked.elapsed() < STOPPED_WITHIN {
        if let Some(status) = child.try_wait().expect("the child can be waited on") {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("{what} was still running {STOPPED_WITHIN:?} after it was asked to stop");
}

/// MV-20's exact shape: a `--no-nmos` pattern, as Settings starts one,
/// from a parent holding the stop signals.
#[test]
fn a_pattern_started_with_its_stop_signals_held_still_stops() {
    let mut child = spawn_with_stops_held(
        Command::new(pattern_bin())
            .env("LUNALUX_CONFIG", no_settings_file())
            .args(["grid", "--size", "64x36", "--rate", "30"])
            .args(["--dest", &format!("127.0.0.1:{}", free_port())])
            .args(["--sdp-out", "-", "--no-nmos", "--overlay", "off"])
            .args(["--duration", "30"])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
    std::thread::sleep(Duration::from_millis(1500));
    let status = stop(
        &mut child,
        libc::SIGTERM,
        "a pattern started with TERM held",
    );
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// `--ptp` waiting for a clock that never locks is a run still starting:
/// nothing on the node yet, so a signal stops it outright.
#[test]
fn a_pattern_waiting_for_a_clock_that_never_locks_stops() {
    let dir = std::env::temp_dir().join(format!("lunalux-n19-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    let region = dir.join("ptp-clock.v1");
    let writer = Arc::new(ClockWriter::create_at(&region, 127).expect("a region to publish"));
    let raw = || SystemTimeBase::new().raw_clock_ns().expect("a raw clock");
    writer.publish(&PublishedClock {
        heartbeat_raw_ns: raw(),
        ..PublishedClock::free_running(127)
    });
    // Alive and never locked: the service is there, the clock is not.
    let beating = Arc::new(AtomicBool::new(true));
    let heartbeat = {
        let (writer, beating) = (Arc::clone(&writer), Arc::clone(&beating));
        std::thread::spawn(move || {
            while beating.load(Ordering::Relaxed) {
                writer.beat(raw());
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let mut child = spawn_with_stops_held(
        Command::new(pattern_bin())
            .env("LUNALUX_CONFIG", no_settings_file())
            .env(lunalux_ptp_clock::REGION_ENV, &region)
            .args(["grid", "--size", "64x36", "--rate", "30"])
            .args(["--dest", &format!("127.0.0.1:{}", free_port())])
            .args(["--sdp-out", "-", "--overlay", "off", "--label", "Waiting"])
            .args(["--node-service-port", &free_port().to_string()])
            .args(["--ptp", "--ptp-wait", "30", "--duration", "30"])
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        child.try_wait().expect("waitable").is_none(),
        "the pattern should still be waiting for the clock"
    );
    stop(&mut child, libc::SIGTERM, "a pattern waiting for the clock");

    beating.store(false, Ordering::Relaxed);
    let _ = heartbeat.join();
    drop(writer);
    std::fs::remove_dir_all(&dir).ok();
}
