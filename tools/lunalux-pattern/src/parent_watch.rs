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
//! P-07: everything on that path has to be incapable of failing. The
//! exit is `libc::_exit`, not `std::process::exit`, and the line it says
//! first goes through `write(2)` rather than `eprintln!` — which panics
//! on a failed write, and so was killing this module's own thread one
//! line before its exit whenever the parent died holding the read end of
//! this process's stderr. See `say` and `hard_exit` below.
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

/// Spawns the watcher thread on the BSD-family kernels `kqueue`'s
/// `EVFILT_PROC` exists on — which is every target this project's
/// `sys/darwin.rs`-style code already special-cases macOS for.
///
/// Written as a pair rather than as a runtime flag around one body: the
/// spawn names [`run`], which does not exist off these platforms, so the
/// two halves genuinely are two functions and saying so is clearer than a
/// `cfg` in the middle of one (the same reason `lunalux-net`'s
/// `build_join_request` is a pair).
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
pub fn watch(parent_pid: u32) {
    std::thread::Builder::new()
        .name("watch-parent".into())
        .spawn(move || run(parent_pid))
        .expect("a thread to watch the parent process");
}

/// The other platforms' parent watch: there is not one (Linux CI, which
/// this workspace still builds and tests on —
/// `../lunalux-meta/interfaces/conventions.md`). The flag is still
/// accepted so the same command line `launcher.rs` sends works
/// everywhere; it simply enforces nothing here yet.
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
pub fn watch(_parent_pid: u32) {}

/// Says one line on stderr, through `write(2)` directly, and cannot fail.
///
/// P-07, and the reason the parent watch was being defeated in the field.
/// `eprintln!` **panics** if the write returns an error — and on this path
/// it usually does. Bench gives every process it launches a piped stderr
/// and reads it on a thread of its own (`launcher.rs`), so the instant
/// Bench is gone the read end is closed and the next write returns
/// `EPIPE`. The panic unwound this thread before it ever reached
/// [`hard_exit`], and a process whose watcher thread has died has nothing
/// left that will ever take it down. That is R-35's ghost, exactly:
/// orphaned onto launchd, `--watch-parent` on its command line naming a
/// pid that is long gone, still burning a core.
///
/// Measured on this machine, same build, only the plumbing changed: with
/// stderr on a file the viewer follows its parent down; with stderr on a
/// pipe whose reader died with the parent, it survives indefinitely.
///
/// Not `std::io::stderr()` either, ignored-error or not: that takes a
/// lock, and the one thing this path must never do is wait on state
/// another thread of a process we have already given up on might hold.
/// `write(2)` takes nothing and blocks on nothing.
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn say(line: &str) {
    // SAFETY: one `write(2)` to fd 2 of a borrowed slice, with the length
    // taken from that same slice. The result is deliberately dropped: a
    // diagnostic that cannot be delivered is not worth doing anything
    // about, and *not being able to fail loudly* is the entire point.
    unsafe {
        let _ = libc::write(2, line.as_ptr().cast(), line.len());
    }
}

/// Leaves this process **now**: `_exit(2)`, not [`std::process::exit`].
///
/// P-07. Both callers below run on the watcher thread, and by the time
/// either fires the parent is already gone — so there is nothing left
/// worth finishing here, and the only thing that matters is that this
/// process actually stops.
///
/// `std::process::exit` does not guarantee that. It runs libc's `atexit`
/// chain on the *calling* thread first, and on macOS most of that chain
/// is not ours: it is the static destructors of every framework the
/// process has loaded. Running them from a background thread while the
/// main thread is inside a framework or a blocking syscall of its own can deadlock on a
/// lock that thread holds — and a process wedged in `exit()` still has
/// all its other threads, still transmitting. `_exit` cannot wedge
/// that way: it runs no handler belonging to anyone, and hands the
/// teardown to the kernel, which nothing this process holds can block.
///
/// This was P-07's stated hypothesis for R-35's ghost, and it was not the
/// cause — see [`say`], which is. It is kept because the hazard is real
/// and free to foreclose, not because it was ever observed.
///
/// Nothing here wants what it skips. This binary registers no `atexit`
/// handler of its own, and L-01's run log is written by its own thread,
/// which flushes after every record and again on a one-second idle timer
/// — the file on disk is already current, and `process::exit` would not
/// have run that thread's teardown either (it drops nothing, on any
/// thread). The only real loss is a partial line still sitting in
/// `stdout`'s buffer; what this module has to say it says on `stderr`,
/// which is unbuffered.
#[cfg(any(
    test,
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn hard_exit(code: i32) -> ! {
    // SAFETY: `_exit` takes an integer, reads no memory of ours, cannot
    // fail, and never returns. Being callable at any moment, from any
    // thread, whatever the rest of the process is in the middle of, is the
    // whole property this path needs.
    unsafe { libc::_exit(code) }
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
            say(&format!(
                "lunalux-pattern: --watch-parent {parent_pid} could not be watched (it may \
                 already be gone) — exiting rather than risk outliving it unseen\n"
            ));
            hard_exit(1);
        }

        let mut event: libc::kevent = std::mem::zeroed();
        loop {
            let n = libc::kevent(kq, std::ptr::null(), 0, &mut event, 1, std::ptr::null());
            if n > 0 && event.filter == libc::EVFILT_PROC && (event.fflags & libc::NOTE_EXIT) != 0 {
                say(&format!(
                    "lunalux-pattern: parent process {parent_pid} exited — following it down\n"
                ));
                hard_exit(1);
            }
            // n <= 0 is a spurious wake (an interrupted syscall) rather
            // than a real answer; the registration above is level, not
            // one-shot, so looping straight back to another blocking call
            // needs no re-arming.
        }
    }
}

#[cfg(test)]
mod tests {
    //! The wedge itself needs a GPU window and a real framework teardown to
    //! reproduce, so what is pinned here is the property that forecloses
    //! it: this module's exit runs nothing on the way out. A child process
    //! registers an `atexit` handler that writes a marker file and then
    //! takes one of the two exits. The shipped path must leave the marker
    //! unwritten — and the control proves `std::process::exit` does write
    //! it, so the absence means something rather than the handler simply
    //! never having worked.

    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    /// The child half, by its full path in this test binary.
    const CHILD_TEST: &str = "parent_watch::tests::takes_one_of_the_two_exits";
    /// What the child should do: `hard` / `soft` for the two exits,
    /// `say` / `eprintln` for the two ways of reporting on the way out.
    const HOW: &str = "LUNALUX_P07_EXIT";
    /// Where the child's `atexit` handler writes, if it ever runs.
    const MARKER: &str = "LUNALUX_P07_MARKER";
    /// The child's exit status. Distinct from anything libtest itself
    /// returns, so the assertion below can tell "left through the exit
    /// under test" from "finished the test normally".
    const CHILD_CODE: i32 = 7;

    /// Set once by the child before it registers the handler; read only by
    /// the handler, which cannot be passed an argument.
    static MARKER_PATH: OnceLock<PathBuf> = OnceLock::new();

    extern "C" fn note_that_exit_handlers_ran() {
        if let Some(path) = MARKER_PATH.get() {
            let _ = std::fs::write(path, b"atexit\n");
        }
    }

    /// Not an assertion of its own: the child half of the two tests below.
    /// In an ordinary run [`HOW`] is unset and this returns having done
    /// nothing at all.
    #[test]
    fn takes_one_of_the_two_exits() {
        let Ok(how) = std::env::var(HOW) else {
            return;
        };
        let marker = std::env::var(MARKER).expect("the parent test to name a marker file");
        MARKER_PATH
            .set(PathBuf::from(marker))
            .expect("one child process, one marker");
        // SAFETY: `atexit` stores a plain `extern "C"` fn pointer, which
        // lives for the program. The handler reads only the `OnceLock`
        // above, written before this call and never written again.
        unsafe {
            libc::atexit(note_that_exit_handlers_ran);
        }
        match how.as_str() {
            "hard" => super::hard_exit(CHILD_CODE),
            "say" => {
                break_stderr();
                super::say("a line nothing can read\n");
                super::hard_exit(CHILD_CODE);
            }
            "eprintln" => {
                break_stderr();
                eprintln!("a line nothing can read");
                super::hard_exit(CHILD_CODE);
            }
            _ => std::process::exit(CHILD_CODE),
        }
    }

    /// Points this process's fd 2 at a pipe whose read end is already
    /// closed, so the next write to stderr returns `EPIPE` — what Bench's
    /// children get the instant Bench dies holding the other end.
    fn break_stderr() {
        // SAFETY: `pipe` fills a two-element array this frame owns; the
        // two fds it returns are then used only by the `close`/`dup2`
        // below, each return value checked before the next call.
        unsafe {
            let mut fds = [0 as libc::c_int; 2];
            assert_eq!(
                libc::pipe(fds.as_mut_ptr()),
                0,
                "a pipe to break stderr with"
            );
            assert_eq!(libc::close(fds[0]), 0, "close the read end");
            assert!(libc::dup2(fds[1], 2) >= 0, "point stderr at it");
        }
    }

    /// Runs this test binary again as a child, asking for one of the two
    /// exits, and answers whether the `atexit` handler ran.
    fn exit_handlers_ran(how: &str) -> bool {
        let marker =
            std::env::temp_dir().join(format!("lunalux-p07-{how}-{}.marker", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let status = Command::new(std::env::current_exe().expect("this test binary's own path"))
            .args([CHILD_TEST, "--exact", "--test-threads", "1"])
            .env(HOW, how)
            .env(MARKER, &marker)
            // The child is a whole test binary; its own libtest chatter
            // would land in the middle of this run's output.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("to re-run this test binary as a child");

        assert_eq!(
            status.code(),
            Some(CHILD_CODE),
            "the child should have left through the exit under test, not through libtest"
        );

        let ran = marker.exists();
        let _ = std::fs::remove_file(&marker);
        ran
    }

    #[test]
    fn the_parent_watch_exit_runs_nothing_on_the_way_out() {
        assert!(
            !exit_handlers_ran("hard"),
            "the parent-watch exit ran an `atexit` handler, so it is `exit`, not `_exit` — \
             the wedge P-07 closes is open again"
        );
    }

    #[test]
    fn and_std_process_exit_would_have_run_them() {
        assert!(
            exit_handlers_ran("soft"),
            "the control did not run its `atexit` handler either, so the test above proves \
             nothing — fix the marker before trusting it"
        );
    }

    /// Runs the child with a deliberately broken stderr and reports
    /// whether it still reached its exit, or was cut down on the way.
    fn reached_its_exit_with_stderr_broken(how: &str) -> bool {
        let status = Command::new(std::env::current_exe().expect("this test binary's own path"))
            // `--nocapture` matters here: libtest otherwise redirects the
            // print macros into a buffer of its own, so `eprintln!` would
            // never touch the fd 2 this child is about to break, and the
            // control below would prove nothing.
            .args([CHILD_TEST, "--exact", "--test-threads", "1", "--nocapture"])
            .env(HOW, how)
            .env(MARKER, std::env::temp_dir().join("unused-by-this-test"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("to re-run this test binary as a child");
        status.code() == Some(CHILD_CODE)
    }

    /// The defect P-07 actually found: the diagnostic on the way out must
    /// not be able to take the process's last chance to leave with it.
    #[test]
    fn the_diagnostic_survives_a_stderr_nothing_is_reading() {
        assert!(
            reached_its_exit_with_stderr_broken("say"),
            "the parent-watch diagnostic did not survive an `EPIPE` on stderr — which is what \
             every Bench-launched process gets the moment Bench dies, and what left R-35's \
             ghost running"
        );
    }

    /// And the control that gives that assertion its meaning: `eprintln!`
    /// panics on exactly that write, which is how the watcher thread was
    /// being killed before it could exit.
    #[test]
    fn and_eprintln_would_not_have() {
        assert!(
            !reached_its_exit_with_stderr_broken("eprintln"),
            "`eprintln!` no longer panics on a failed write, so the test above no longer \
             distinguishes anything — check what changed before trusting it"
        );
    }
}
