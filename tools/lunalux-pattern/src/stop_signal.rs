//! The first Ctrl-C or `kill` ends an advertised run the way `--duration`
//! does (UI-04), so the pattern leaves the machine's node the moment it
//! stops instead of up to a lease later.
//!
//! A pattern on the node is advertised as *already on the wire*. Killed
//! outright, it stays there, claiming to send, until the node service's
//! lease runs out (30 s, R-35's floor for a process that gets no say) —
//! and Ctrl-C and `kill` are exactly how a terminal or a script stops one.
//! So the first SIGINT/SIGTERM only asks the frame loop to finish; the run
//! then shuts its session down and gives its lease back on the way out.
//! The handler resets itself (`SA_RESETHAND`), so a second signal kills
//! the process as it always did.
//!
//! Installed only for a run that is advertising: a `--no-nmos` run — every
//! pattern Bench launches — stops on a signal exactly as before.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // An atomic store is async-signal-safe; nothing else happens here.
    REQUESTED.store(true, Ordering::Relaxed);
}

/// Routes the first SIGINT and SIGTERM to [`requested`].
pub fn install() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed `sigaction` is a valid starting value; the
        // handler only stores to an atomic, which is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESETHAND;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Whether a stop has been asked for.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::Relaxed)
}
