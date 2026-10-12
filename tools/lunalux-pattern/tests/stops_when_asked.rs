//! A pattern stops when it is asked (N-19), whoever started it and
//! whatever it is doing.
//!
//! MV-20 found one of Settings' patterns five hours old, ignoring SIGTERM
//! and SIGINT. The engine holds both for its own clean quit (R-43), and a
//! signal mask survives `exec`, so every process it started had them held.
//! Every run here is the real binary, started that way.
//!
//! The brief's acceptance — 45 s in each state, then one TERM — is
//! [`acceptance_every_state_after_45_s`], `#[ignore]`d so the suite stays
//! short; the same states run for a second or two in the suite.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_codec_host::PLUGIN_EXTENSION;
use lunalux_ports::free_port;
use lunalux_ptp_clock::{ClockWriter, PublishedClock};
use lunalux_timebase::{SystemTimeBase, TimeBase};

mod common;
use common::{no_settings_file, pattern_bin, spawn_with_stops_held, until, Hosted};

/// The brief's bound on a stop, from the signal to the process gone.
const STOPPED_WITHIN: Duration = Duration::from_millis(2500);

/// Sends `signal`, then waits up to [`STOPPED_WITHIN`] for the process to
/// be gone, and answers how it ended and how long that took. A process
/// still there is killed, so a failing test leaves nothing sending.
fn stop(child: &mut Child, signal: libc::c_int, what: &str) -> (ExitStatus, Duration) {
    // SAFETY: a signal to a child this test started and has not reaped.
    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
    let asked = Instant::now();
    while asked.elapsed() < STOPPED_WITHIN {
        if let Some(status) = child.try_wait().expect("the child can be waited on") {
            return (status, asked.elapsed());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("{what} was still running {STOPPED_WITHIN:?} after it was asked to stop");
}

/// A machine's PTP clock region that is alive and never locks: the
/// service is there, the clock is not. Retired on drop.
struct UnlockedClock {
    dir: PathBuf,
    region: PathBuf,
    beating: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
}

impl UnlockedClock {
    fn publish(name: &str) -> UnlockedClock {
        let dir = std::env::temp_dir().join(format!("lunalux-n19-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let region = dir.join("ptp-clock.v1");
        let writer = ClockWriter::create_at(&region, 127).expect("a region to publish");
        let raw = || SystemTimeBase::new().raw_clock_ns().expect("a raw clock");
        writer.publish(&PublishedClock {
            heartbeat_raw_ns: raw(),
            ..PublishedClock::free_running(127)
        });
        let beating = Arc::new(AtomicBool::new(true));
        let heartbeat = {
            let beating = Arc::clone(&beating);
            std::thread::spawn(move || {
                while beating.load(Ordering::Relaxed) {
                    writer.beat(raw());
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
        };
        UnlockedClock {
            dir,
            region,
            beating,
            heartbeat: Some(heartbeat),
        }
    }
}

impl Drop for UnlockedClock {
    fn drop(&mut self) {
        self.beating.store(false, Ordering::Relaxed);
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// The `lunalux-codec-null` plugin cargo built for this run, staged in a
/// folder of its own for `--codec-dir` (the way `latency_pair.rs` does).
fn null_codec_dir(scratch: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let name = format!("liblunalux_codec_null.{PLUGIN_EXTENSION}");
    let built = exe
        .ancestors()
        .skip(1)
        .take(3)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} was not built beside {}", exe.display()));
    let dir = scratch.join("codecs");
    std::fs::create_dir_all(&dir).expect("a codec folder");
    std::fs::copy(built, dir.join(format!("null.{PLUGIN_EXTENSION}"))).expect("the null codec");
    dir
}

/// One run of the binary, in one of its states.
struct State {
    what: &'static str,
    /// The label it is advertised under, `None` for `--no-nmos`.
    label: Option<&'static str>,
    args: Vec<String>,
    /// What one TERM should end it with: a clean exit for a run that took
    /// the request, the signal's own default for one that had nothing to
    /// give back.
    clean: bool,
}

/// Every state a long-running pattern can be in, sending `size` frames.
fn states(size: &str, host: &Hosted, codecs: &Path, sdp: &Path) -> Vec<State> {
    let dest = || format!("127.0.0.1:{}", free_port());
    let node = host.port.to_string();
    let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    vec![
        State {
            what: "a picture (the frame loop)",
            label: Some("N19 picture"),
            args: args(&[
                "grid",
                "--size",
                size,
                "--rate",
                "60",
                "--dest",
                &dest(),
                "--sdp-out",
                "-",
                "--label",
                "N19 picture",
                "--node-service-port",
                &node,
            ]),
            clean: true,
        },
        State {
            what: "a picture and its compressed twin",
            label: Some("N19 pair"),
            args: args(&[
                "grid",
                "--size",
                size,
                "--rate",
                "60",
                "--dest",
                &dest(),
                "--sdp-out",
                sdp.to_str().unwrap(),
                "--codec",
                "null",
                "--codec-dir",
                codecs.to_str().unwrap(),
                "--codec-dest",
                &dest(),
                "--label",
                "N19 pair",
                "--node-service-port",
                &node,
            ]),
            clean: true,
        },
        State {
            what: "a tone",
            label: Some("N19 tone"),
            args: args(&[
                "tone",
                "--dest",
                &dest(),
                "--sdp-out",
                "-",
                "--label",
                "N19 tone",
                "--node-service-port",
                &node,
            ]),
            clean: true,
        },
        State {
            what: "a Settings row (--no-nmos)",
            label: None,
            args: args(&[
                "grid",
                "--size",
                size,
                "--rate",
                "60",
                "--dest",
                &dest(),
                "--sdp-out",
                "-",
                "--no-nmos",
            ]),
            clean: false,
        },
        State {
            what: "a run waiting for a clock that never locks",
            label: None,
            args: args(&[
                "grid",
                "--size",
                size,
                "--rate",
                "60",
                "--dest",
                &dest(),
                "--sdp-out",
                "-",
                "--label",
                "N19 waiting",
                "--node-service-port",
                &node,
                "--ptp",
                "--ptp-wait",
                "600",
            ]),
            clean: false,
        },
    ]
    .into_iter()
    .map(|mut state| {
        if state.args[0] != "tone" {
            state.args.extend(args(&["--overlay", "off"]));
        }
        state.args.extend(args(&["--duration", "600"]));
        state
    })
    .collect()
}

/// Starts every state, lets them run `for_`, then stops each with one TERM
/// and checks it went within the bound and gave its lease back.
fn run_every_state(size: &str, for_: Duration) {
    let host = Hosted::start();
    let clock = UnlockedClock::publish(size);
    let codecs = null_codec_dir(&clock.dir);
    let sdp = clock.dir.join("pair.sdp");
    let mut running: Vec<(State, Child)> = states(size, &host, &codecs, &sdp)
        .into_iter()
        .map(|state| {
            let child = spawn_with_stops_held(
                Command::new(pattern_bin())
                    .env("LUNALUX_CONFIG", no_settings_file())
                    .env(lunalux_ptp_clock::REGION_ENV, &clock.region)
                    .args(&state.args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            );
            (state, child)
        })
        .collect();
    for (state, _) in &running {
        if let Some(label) = state.label {
            let advertised = format!("Rack 3 Mac · {label}");
            until(&format!("{} to appear on the node", state.what), || {
                host.sender(&advertised).is_some()
            });
        }
    }
    std::thread::sleep(for_);

    let mut failures = Vec::new();
    for (state, child) in &mut running {
        if let Ok(Some(early)) = child.try_wait() {
            failures.push(format!(
                "{} ended on its own before the stop: {early:?}",
                state.what
            ));
            continue;
        }
        let (status, took) = stop(child, libc::SIGTERM, state.what);
        eprintln!("{:<45} stopped in {took:>9.1?} ({status:?})", state.what);
        let ended_right = if state.clean {
            status.success()
        } else {
            status.signal() == Some(libc::SIGTERM)
        };
        if !ended_right {
            failures.push(format!("{} ended {status:?}", state.what));
        }
        if let Some(label) = state.label {
            if host.sender(&format!("Rack 3 Mac · {label}")).is_some() {
                failures.push(format!("{} is gone and still on the node", state.what));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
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
    let (status, _) = stop(
        &mut child,
        libc::SIGTERM,
        "a pattern started with TERM held",
    );
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// `--ptp` waiting for a clock that never locks is a run still starting:
/// nothing on the node yet, so a signal stops it outright.
#[test]
fn a_pattern_waiting_for_a_clock_that_never_locks_stops() {
    let clock = UnlockedClock::publish("waiting");
    let mut child = spawn_with_stops_held(
        Command::new(pattern_bin())
            .env("LUNALUX_CONFIG", no_settings_file())
            .env(lunalux_ptp_clock::REGION_ENV, &clock.region)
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
}

/// Every state, for a moment: one TERM each, gone within 2.5 s, and each
/// advertised run's lease given back.
#[test]
fn every_state_stops_on_one_term() {
    run_every_state("64x36", Duration::from_secs(2));
}

/// The brief's acceptance: every state, 720p60 where there is a picture,
/// 45 s, then one TERM each. Run it by name:
/// `cargo test -p lunalux-pattern --release --test stops_when_asked -- --ignored --nocapture`.
#[test]
#[ignore = "45 s of 720p60 in five states at once; the brief's acceptance, run by name"]
fn acceptance_every_state_after_45_s() {
    run_every_state("1280x720", Duration::from_secs(45));
}
