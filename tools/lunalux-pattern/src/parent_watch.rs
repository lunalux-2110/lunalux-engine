//! Dies with its parent (P-03): when this binary is started with
//! `--watch-parent <pid>` (as `lunalux-bench`'s own launcher always does —
//! see `lunalux-bench`'s `launcher.rs`), a background thread here watches
//! that pid via `kqueue`'s `EVFILT_PROC`/`NOTE_EXIT` and exits this process
//! the moment it is gone.
//!
//! This is the closing half of the ledger P-03 was opened over: a
//! Bench-launched `lunalux-pattern` was found still sending to an inactive
//! `bridge0` ten hours after the Bench that started it was gone. Bench
//! *quitting* already reaps its children (it kills every launched process
//! on every exit path); the gap was Bench *crashing* — no signal, no
//! chance to run its own cleanup, nothing left to notice.
//!
//! # Why watch, not a process group
//!
//! macOS has no equivalent of Linux's `PR_SET_PDEATHSIG` (a parent-side
//! call the child makes to be signalled automatically on the parent's
//! exit). The two remaining shapes are:
//!
//! - **A process group, with a monitor.** Put every launched child in
//!   Bench's process group and have something send `killpg` when the
//!   group's leader disappears. But a group is only a *label* for
//!   `kill(-pgid, sig)` to broadcast to — a plain `kill -9 <bench-pid>`
//!   (the acceptance test's own words) targets one pid, not the group, and
//!   changes nothing for the other members. Something would have to
//!   *notice* the leader's death and issue the broadcast, which means a
//!   third, standing process — one more thing that itself must never be
//!   orphaned, which is the exact problem this brief exists to close, not
//!   move sideways.
//! - **`kqueue`/`EVFILT_PROC`, from the child.** The child already has the
//!   parent's pid (it was told at spawn); it registers a kernel-level
//!   watch on that specific pid and blocks until the kernel says the pid
//!   is gone — which fires on *any* exit path, crash included, with no
//!   cooperation needed from the parent and no third process. This is the
//!   BSD idiom for "watch a pid you are not the kernel's registered parent
//!   of" (this process *is* Bench's direct child, but `waitpid` is not
//!   available to a process for anyone but its own children, and even if
//!   it were, waiting is not what a still-running child needs to do with
//!   its own event loop). Chosen for exactly that: no extra process, no
//!   signal cooperation required of the thing that might be crashing.

use std::process;

/// Platforms `kqueue`/`EVFILT_PROC` exists on — BSD-family kernels, which
/// is every target this project's `sys/darwin.rs`-style code already
/// special-cases macOS for (`rust-toolchain.toml`, CLAUDE.md: "ARM Mac
/// first").
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
const HAVE_EVFILT_PROC: bool = true;
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
const HAVE_EVFILT_PROC: bool = false;

/// Spawns the watcher thread. A no-op on a platform `kqueue` does not
/// exist on (Linux CI, which this workspace still builds and tests on —
/// `../lunalux-meta/interfaces/conventions.md`): the flag is still
/// accepted there so the same command line launcher.rs sends works
/// everywhere, it simply enforces nothing on that platform yet.
pub fn watch(parent_pid: u32) {
    if !HAVE_EVFILT_PROC {
        return;
    }
    std::thread::Builder::new()
        .name("watch-parent".into())
        .spawn(move || run(parent_pid))
        .expect("a thread to watch the parent process");
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn run(parent_pid: u32) {
    // SAFETY: three raw kqueue calls, the same shape as this crate's own
    // socket-timestamp `recvmsg`/`setsockopt` FFI (`lunalux-net/src/sys.rs`):
    // every buffer handed to the kernel is a local, correctly-sized,
    // zero-initialised struct, and every return value is checked before its
    // contents are trusted.
    unsafe {
        let kq = libc::kqueue();
        if kq < 0 {
            // No watch is safer than pretending one exists: this process
            // simply behaves as it did before P-03 rather than looping on
            // a broken kqueue.
            return;
        }

        let mut change: libc::kevent = std::mem::zeroed();
        change.ident = parent_pid as libc::uintptr_t;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD | libc::EV_ENABLE;
        change.fflags = libc::NOTE_EXIT;

        // Register-only: 0 as the "events wanted back" count with a null
        // output buffer, matching `kevent(2)`'s own documented way to add a
        // filter without also blocking for one.
        if libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
            // Most likely ESRCH: the parent is already gone by the time
            // this thread got scheduled. Waiting for an event that can
            // never arrive would strand this process exactly like the bug
            // this module exists to close.
            eprintln!(
                "lunalux-pattern: --watch-parent {parent_pid} could not be watched (it may \
                 already be gone) — exiting rather than risk outliving it unseen"
            );
            process::exit(1);
        }

        let mut event: libc::kevent = std::mem::zeroed();
        loop {
            let n = libc::kevent(kq, std::ptr::null(), 0, &mut event, 1, std::ptr::null());
            if n > 0 && event.filter == libc::EVFILT_PROC && (event.fflags & libc::NOTE_EXIT) != 0 {
                eprintln!(
                    "lunalux-pattern: parent process {parent_pid} exited — following it down"
                );
                process::exit(1);
            }
            // n <= 0 is a spurious wake (an interrupted syscall) rather
            // than a real answer; the registration above is level, not
            // one-shot, so looping straight back to another blocking call
            // needs no re-arming.
        }
    }
}
