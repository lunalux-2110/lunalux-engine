//! The first Ctrl-C or `kill` ends an advertised run the way `--duration`
//! does (UI-04), so the pattern leaves the machine's node the moment it
//! stops instead of up to a lease later.
//!
//! A pattern on the node is advertised as *already on the wire*. Killed
//! outright, it stays there, claiming to send, until the node service's
//! lease runs out (30 s, R-35's floor for a process that gets no say) —
//! and Ctrl-C and `kill` are exactly how a terminal or a script stops one.
//! So the first SIGINT/SIGTERM only asks the frame loop to finish; the run
//! then gives its lease back and shuts its session down on the way out.
//!
//! Installed only for a run that is advertising, once it does: a
//! `--no-nmos` run — every pattern Settings launches — and a run still
//! starting (`--ptp`'s wait for the clock included) stop on a signal's
//! default action, which is the right stop for a run with nothing on the
//! node to give back.
//!
//! # A stop is a stop (N-19)
//!
//! MV-20 found one of Settings' patterns five hours old, ignoring SIGTERM
//! and SIGINT; only SIGKILL ended it. Three rules close every way that can
//! happen:
//!
//! - **The signals are not held.** The engine holds TERM, INT and HUP for
//!   its own clean quit (R-43), and a signal mask survives `exec`: every
//!   process the engine started had all three held, and a held signal is
//!   never delivered — to a handler or to the default action. That was
//!   MV-20's pattern. [`accept_stops`] lets them through again, first
//!   thing in `main`, whoever started this process.
//! - **Any second signal kills**, whichever of the two came first: the
//!   first one puts both back to their default action.
//! - **A stop has a deadline.** A run still going [`DEADLINE`] after the
//!   first signal ends itself, non-zero, with one line saying which
//!   [`Stage`] it was in. Every loop and wait in this tool reads
//!   [`requested`]; the deadline is for whatever it waits on that is not
//!   this tool's.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// Set once the handlers are in place, not when installing begins: a
/// signal sent on its say-so must never meet the default action.
static HANDLING: AtomicBool = AtomicBool::new(false);
static STAGE: AtomicU8 = AtomicU8::new(Stage::Starting as u8);

/// The signals that stop a run.
const STOPS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

/// How long a run may take to end after it was asked to. The frame loop
/// ends within a frame, and leaving the node and shutting the session down
/// take tens of milliseconds; two seconds is only ever reached by a run
/// that is stuck.
pub const DEADLINE: Duration = Duration::from_secs(2);

/// How often the deadline's thread looks for a request: a load of one
/// atomic, far below anything the machine notices, and small against the
/// deadline itself.
const WATCH: Duration = Duration::from_millis(50);

/// Where a run is, for the line the deadline says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Starting,
    Sending,
    WaitingForBuffer,
    WaitingForQueue,
    LeavingNode,
    ShuttingDown,
}

impl Stage {
    const ALL: [Stage; 6] = [
        Stage::Starting,
        Stage::Sending,
        Stage::WaitingForBuffer,
        Stage::WaitingForQueue,
        Stage::LeavingNode,
        Stage::ShuttingDown,
    ];

    fn describe(self) -> &'static str {
        match self {
            Stage::Starting => "starting",
            Stage::Sending => "sending",
            Stage::WaitingForBuffer => "waiting for a free frame buffer",
            Stage::WaitingForQueue => "waiting for the sender to take a frame",
            Stage::LeavingNode => "leaving the node",
            Stage::ShuttingDown => "shutting the sender down",
        }
    }
}

/// Records where the run is. One relaxed store: cheap enough for the frame
/// loop.
pub fn at(stage: Stage) {
    STAGE.store(stage as u8, Ordering::Relaxed);
}

fn stage() -> Stage {
    let raw = STAGE.load(Ordering::Relaxed);
    Stage::ALL
        .into_iter()
        .find(|stage| *stage as u8 == raw)
        .unwrap_or(Stage::Starting)
}

/// Lets SIGINT, SIGTERM and SIGHUP through, whatever mask this process
/// inherited. Called first in `main`, before any thread exists, so every
/// thread started afterwards inherits the open mask.
///
/// Dispositions are left alone: a signal someone chose to ignore (`nohup`)
/// stays ignored. Only a held signal is released, and holding one is never
/// something a caller of this tool meant.
pub fn accept_stops() {
    // SAFETY: `sigemptyset` initialises the set it is handed, `sigaddset`
    // only writes into that set, and `pthread_sigmask` reads it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    // An atomic store and `sigaction` are async-signal-safe; nothing else
    // happens here.
    REQUESTED.store(true, Ordering::Relaxed);
    // Whichever came first, the next of either kind takes the default
    // action and kills.
    for signal in STOPS {
        // SAFETY: a zeroed `sigaction` with `SIG_DFL` is a valid value.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Routes the first SIGINT or SIGTERM to [`requested`], and starts the
/// [`DEADLINE`] that follows it. Safe to call more than once: a run with a
/// compressed twin advertises twice.
pub fn install() {
    if INSTALLED.swap(true, Ordering::Relaxed) {
        return;
    }
    for signal in STOPS {
        // SAFETY: a zeroed `sigaction` is a valid starting value; the
        // handler only does what is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    HANDLING.store(true, Ordering::Release);
    let _ = std::thread::Builder::new()
        .name("stop-deadline".into())
        .spawn(|| enforce_deadline(DEADLINE));
}

/// Whether a signal is a clean stop for this run — it is advertising —
/// rather than its default action. The parent watch asks, to choose
/// between this stop and `_exit` (P-08).
pub fn installed() -> bool {
    HANDLING.load(Ordering::Acquire)
}

/// Waits for a stop to be asked for, then gives the run `deadline` to end.
/// A process that is still here says where it was and leaves.
fn enforce_deadline(deadline: Duration) {
    while !requested() {
        std::thread::sleep(WATCH);
    }
    let asked = Instant::now();
    while asked.elapsed() < deadline {
        std::thread::sleep(WATCH);
    }
    say(&format!(
        "pattern: still running {:.0} s after it was asked to stop, while {} — ending it now\n",
        deadline.as_secs_f64(),
        stage().describe()
    ));
    // SAFETY: `_exit` cannot fail and never returns. Not `process::exit`:
    // the run is stuck, and `exit` runs handlers on this thread that could
    // wait on whatever the stuck thread holds (P-07, `parent_watch.rs`).
    unsafe { libc::_exit(1) }
}

/// One line on stderr through `write(2)`, which takes no lock and cannot
/// panic — the stuck thread may hold stderr's.
fn say(line: &str) {
    // SAFETY: one write of a borrowed slice, its length taken from it.
    unsafe {
        let _ = libc::write(2, line.as_ptr().cast(), line.len());
    }
}

/// Whether a stop has been asked for.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    //! Each case runs this test binary again as a child (the shape of
    //! `parent_watch`'s tests), because what is under test is a process's
    //! signal dispositions and its exit.

    use super::*;
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    const CHILD_TEST: &str = "stop_signal::tests::child";
    const CASE: &str = "LUNALUX_N19_CASE";

    /// Not an assertion of its own: the child half of the tests below. In
    /// an ordinary run [`CASE`] is unset and this does nothing.
    #[test]
    fn child() {
        let Ok(case) = std::env::var(CASE) else {
            return;
        };
        install();
        // SAFETY: `raise` sends a signal to this process.
        let raise = |signal| unsafe {
            libc::raise(signal);
        };
        match case.as_str() {
            // Asked once, then stuck: the deadline ends it.
            "stuck" => {
                at(Stage::WaitingForQueue);
                raise(libc::SIGTERM);
                std::thread::sleep(Duration::from_secs(30));
            }
            // TERM, then INT: the second kills, though it is a different
            // signal (MV-20's own order).
            "term-int" => {
                raise(libc::SIGTERM);
                raise(libc::SIGINT);
                std::thread::sleep(Duration::from_secs(30));
            }
            "int-term" => {
                raise(libc::SIGINT);
                raise(libc::SIGTERM);
                std::thread::sleep(Duration::from_secs(30));
            }
            other => panic!("no such case {other}"),
        }
        std::process::exit(9);
    }

    /// Runs the child case; answers its exit, its stderr and how long it
    /// took.
    fn run(case: &str) -> (std::process::ExitStatus, String, Duration) {
        let started = Instant::now();
        let mut child = Command::new(std::env::current_exe().expect("this test binary"))
            .args([CHILD_TEST, "--exact", "--test-threads", "1", "--nocapture"])
            .env(CASE, case)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("to re-run this test binary as a child");
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .ok();
        let status = child.wait().expect("the child exits");
        (status, stderr, started.elapsed())
    }

    #[test]
    fn a_stuck_run_ends_itself_and_says_where_it_was() {
        let (status, stderr, took) = run("stuck");
        assert_eq!(status.code(), Some(1), "{status:?}: {stderr}");
        assert!(
            stderr.contains("while waiting for the sender to take a frame — ending it now"),
            "{stderr}"
        );
        // The brief's 2.5 s, plus a second for starting a test binary on a
        // loaded machine.
        assert!(took < Duration::from_millis(3500), "{took:?}");
        assert!(took >= DEADLINE, "ended before its deadline: {took:?}");
    }

    #[test]
    fn a_second_signal_kills_whichever_came_first() {
        for (case, second) in [("term-int", libc::SIGINT), ("int-term", libc::SIGTERM)] {
            let (status, stderr, took) = run(case);
            assert_eq!(
                status.signal(),
                Some(second),
                "{case}: {status:?}: {stderr}"
            );
            assert!(
                took < DEADLINE,
                "{case}: the second signal did not kill: {took:?}"
            );
        }
    }

    #[test]
    fn a_stage_reads_back_as_itself() {
        for stage in Stage::ALL {
            at(stage);
            assert_eq!(super::stage(), stage);
        }
        at(Stage::Starting);
    }
}
