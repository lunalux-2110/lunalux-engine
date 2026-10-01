//! A termination signal as a clean quit — one copy, for every app-shaped
//! tool built on this crate: LunaLux Viewer (V-06) and the wall (MV-24).
//!
//! Before MV-24 the wall had no signal path at all: `SIGTERM` (a
//! `systemctl stop`, a logout, the uninstaller, a script) ended it by
//! default action, and its tiles and outputs stayed on the node until
//! their lease ran out (N-19's finding, the same shape MV-20 hit in the
//! pattern tool). Viewer already had this pattern as a private copy; this
//! module is that copy, shared, so a third tool never grows a third one.
//!
//! # A signal never asks
//!
//! The quit question (MV-17's prompt) is for a person at the window — ⌘Q,
//! the menu, the Dock. A signal means stop: [`quit_on_termination`] asks
//! for the tool's own ordinary quit (the same one a script's `--duration`
//! or a restart uses), never the one that can put up a dialog.
//!
//! # Children inherit the held signals too
//!
//! A signal mask survives `exec`, and `std::process::Command` does not
//! clear it (measured on macOS and on the-brain, N-19 — the engine's own
//! `startup.rs` had said it did, wrongly, and so did Viewer's). Anything
//! Viewer or the wall starts for longer than a blocking call — opening the
//! settings page in a browser, relaunching itself — goes through
//! [`release_held_signals`], or it cannot be stopped by anything but
//! `SIGKILL` (MV-20's five-hour pattern, in miniature).

use std::time::Duration;

/// The signals that end an app from outside: `SIGTERM` (a logout, a
/// package removal, `systemctl stop`, the uninstaller), `SIGINT` (Ctrl-C
/// in a terminal) and `SIGHUP` (the terminal closing).
const TERMINATION: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

fn termination_set() -> libc::sigset_t {
    // SAFETY: `sigemptyset` initialises the set it is handed, and
    // `sigaddset` only writes into that initialised set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in TERMINATION {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

/// Hold the termination signals for [`quit_on_termination`]'s thread to
/// take. Call it first, while the process is still one thread: every
/// thread started afterwards inherits the mask, so none of them can be the
/// one a signal kills the process through — including a thread this
/// crate's event loop or receive engine starts.
pub fn hold_termination_signals() {
    let set = termination_set();
    // SAFETY: a valid, initialised set, and no previous mask wanted.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
}

/// Starts `command`'s process with the termination signals this app holds
/// let through again, so it stops on `SIGTERM` like any process started
/// from a terminal.
///
/// Done between `fork` and `exec`, in the child only: releasing them on
/// the spawning thread would open a window in which a signal meant for
/// this app's own clean quit killed it instead.
pub fn release_held_signals(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let set = termination_set();
        // SAFETY: the closure runs in the child between `fork` and `exec`,
        // where only async-signal-safe calls are allowed; `sigprocmask` is
        // one, and it reads a set built before the fork.
        unsafe {
            command.pre_exec(move || {
                libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// A thread that waits for a termination signal, then asks for a quit
/// through `on_signal` — never the tool's asking one — and ends the
/// process if that quit has not finished within `deadline`.
///
/// `who` names the app in the words this prints. `on_signal` does whatever
/// this app's own ordinary, no-questions-asked quit is (Viewer:
/// `Desk::quit`; the wall: closing its one window, [`WindowHandle::close`]
/// (`crate::app::WindowHandle::close`)) and returns whether anything was
/// there to hear it.
///
/// **`false` does not end the process sooner** (MV-26). Nothing hearing it
/// means a quit is already under way some other way — a window that could
/// not open, a closed window — and that quit is still taking its outputs
/// and tiles off the node. Ending at once cut it short: on a headless box
/// the signal arrived while the wall was tearing down after its window
/// failed, and its output stayed on the node for its lease. A process
/// whose own quit finishes ends when it does; the deadline only ever ends
/// one that does not.
pub fn quit_on_termination(
    who: &'static str,
    deadline: Duration,
    on_signal: impl FnOnce() -> bool + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("termination".into())
        .spawn(move || {
            let set = termination_set();
            let mut signal: libc::c_int = 0;
            // SAFETY: a valid set and a valid out-pointer; `sigwait` only
            // fails on an invalid set, and then waits again.
            while unsafe { libc::sigwait(&set, &mut signal) } != 0 {}
            // The quit first, the words after: nothing on this path may
            // stand between a signal and the quit it asks for.
            let heard = on_signal();
            lunalux_log::say!(
                "{who}: asked to quit — {}",
                if heard {
                    "saving and leaving the network"
                } else {
                    "already on its way out"
                }
            );
            // A tool that has not gone in this long will not go on its
            // own — its control thread is gone, or a window will not
            // close. A signal is a promise to end, so it ends; the node
            // takes its receivers and senders off when their lease runs
            // out.
            std::thread::sleep(deadline);
            lunalux_log::say!("{who}: did not quit within {deadline:?}; ending now");
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        lunalux_log::say!("{who}: no thread to quit cleanly on a termination signal ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child started with the held signals released can be stopped with
    /// `SIGTERM`, though this process holds it — the same control N-19
    /// proved for the engine's own copy of this function, run here so a
    /// third tool never has to prove it a third time. The child is
    /// `sleep`, which never touches its own mask, unlike a shell (Linux's
    /// `dash` clears its mask at startup, which would pass the control
    /// below for the wrong reason).
    #[cfg(unix)]
    #[test]
    fn a_child_is_started_with_the_held_signals_released() {
        use std::os::unix::process::ExitStatusExt;
        let stopped_by_term = |release: bool| {
            let mut command = std::process::Command::new("sleep");
            command.arg("5");
            if release {
                release_held_signals(&mut command);
            }
            // Held on this thread only, as an app holds them on every
            // thread, and put back after.
            let set = termination_set();
            let mut before: libc::sigset_t = unsafe { std::mem::zeroed() };
            // SAFETY: valid sets; this changes only the calling thread.
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut before) };
            let spawned = command.spawn();
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
            let mut child = spawned.expect("run sleep");
            // SAFETY: a signal to a child this test started.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let asked = std::time::Instant::now();
            while asked.elapsed() < std::time::Duration::from_secs(1) {
                if let Some(status) = child.try_wait().expect("waitable") {
                    return status.signal() == Some(libc::SIGTERM);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            false
        };
        assert!(
            stopped_by_term(true),
            "a child this app started could not be stopped with SIGTERM"
        );
        // The control: without it the child inherits the held signal and
        // keeps running (MV-20).
        assert!(
            !stopped_by_term(false),
            "an inherited mask no longer holds the signal, so the assertion above proves nothing"
        );
    }
}
