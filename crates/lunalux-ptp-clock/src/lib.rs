//! The shared PTP clock: one mmap'd page, one writer, every tool a
//! reader.
//!
//! Interface doc: `../lunalux-meta/interfaces/ptp-shared-clock.md`
//! (DRAFT). Decision: **ADR 0030 §6** — *the shared clock crosses process
//! boundaries by shared memory*.
//!
//! # Why this exists
//!
//! PTP-01 and PTP-02 built a follower that locks and a media clock that
//! derives from it, but both lived *inside* whichever tool asked for
//! them. Two tools meant two followers: two opinions of the same wall
//! clock, two PTP ports on the network, two Delay_Req streams, and an
//! acquisition wait paid again on every launch. Time is a property of the
//! **machine**, not of a process (ADR 0030), so the follower moved into
//! the machine's node service and this is how its clock gets out.
//!
//! # The shape of it
//!
//! - [`ClockWriter`] — the service's half. Creating one claims the host's
//!   clock with an exclusive `flock`, so a second service refuses to
//!   start rather than presenting a second PTP port. Dropping one unlinks
//!   the region, which is the whole of "PTP is off".
//! - [`HostClock`] — a tool's half. Mapped read-only, opened once, read
//!   per packet.
//! - [`HostTimeBase`] — a [`TimeBase`](lunalux_timebase::TimeBase) over
//!   it, so a sender's media clock is the host's grandmaster time without
//!   the sender knowing anything about PTP.
//!
//! What crosses is only what a sender needs: the affine estimate, lock
//! state, the error bound, and the grandmaster's identity and domain —
//! the last because an SDP line must name the master and a `TimeBase`
//! that had to make an HTTP request to do it would put a service's port
//! and lease in the path of every stream description. Everything a
//! *person* needs — frequency trend, path delay, the grandmaster's
//! priority and class, the cross-domain scan — travels the node service's
//! control channel, where PTP-04 reads it.
//!
//! # Using it
//!
//! ```no_run
//! use lunalux_ptp_clock::{ClockError, HostClock};
//! use lunalux_timebase::TimeBase;
//!
//! match HostClock::open() {
//!     Ok(clock) => {
//!         let timebase = clock.timebase();
//!         // Per packet, and this is the whole cost:
//!         let _media_time = timebase.now();
//!     }
//!     // The everyday answer on a machine nobody turned PTP on for.
//!     Err(e) if e.is_off() => eprintln!("free-running: {e}"),
//!     Err(e) => eprintln!("no clock: {e}"),
//! }
//! ```

#![deny(missing_docs)]

mod error;
mod map;
pub mod reader;
pub mod region;
mod writer;

use std::path::PathBuf;

pub use error::ClockError;
pub use reader::{grandmaster_of, HostClock, HostTimeBase, STALE_AFTER};
pub use region::{LockState, Mechanism, PublishedClock, REGION_LEN, VERSION};
pub use writer::ClockWriter;

/// The environment variable that moves the region, for a machine running
/// two LunaLux installs — and for the cross-process test, which must not
/// touch the developer's own clock.
pub const REGION_ENV: &str = "LUNALUX_PTP_CLOCK";

/// The region's filename. **The version is in it** (`machine-node-service
/// .md`'s rule, applied to a file): a v2 region is a second file served
/// beside this one, so an old reader never maps a new layout and misreads
/// it as its own.
pub const REGION_FILE: &str = "ptp-clock.v1";

/// Where this machine's PTP clock lives.
///
/// | Platform | Path |
/// |----------|------|
/// | macOS | `~/Library/Caches/LunaLux/ptp-clock.v1` |
/// | Linux and other Unix | `$XDG_RUNTIME_DIR/lunalux/…`, else `$XDG_CACHE_HOME/lunalux/…`, else `~/.cache/lunalux/…` |
///
/// [`REGION_ENV`] overrides both. The directory is created `0700` and the
/// file `0600` — the region is per user, because a clock another user
/// could write is a clock that can lie to your sender.
///
/// It is regenerable runtime state, never settings and never evidence:
/// deleting it while nothing is running costs nothing, and a machine that
/// purges it under a running service costs that service's readers a
/// remap, not a wrong time.
pub fn region_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(REGION_ENV) {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    directory().join(REGION_FILE)
}

#[cfg(target_os = "macos")]
fn directory() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join("Library/Caches/LunaLux"),
        None => PathBuf::from("."),
    }
}

#[cfg(not(target_os = "macos"))]
fn directory() -> PathBuf {
    // `$XDG_RUNTIME_DIR` is exactly this: per-user, cleared when the user
    // logs out, and the right home for something whose whole meaning is
    // "a service is running". The cache directory is the fallback for a
    // session that has none (a bare `ssh` login on some distributions).
    if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(run).join("lunalux");
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(cache).join("lunalux");
    }
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(".cache/lunalux"),
        None => PathBuf::from("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The version is in the filename, so two LunaLux builds with
    /// different layouts cannot meet on one page.
    #[test]
    fn the_region_filename_carries_its_version() {
        assert!(REGION_FILE.ends_with(&format!("v{VERSION}")));
    }

    /// The override wins over every platform rule — this is the seam the
    /// cross-process test stands on, so it is worth an assertion rather
    /// than a comment.
    ///
    /// Serialised with the other environment test below: `set_var` is
    /// process-wide and two tests racing it would flake.
    #[test]
    fn an_explicit_path_overrides_the_platform_default() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os(REGION_ENV);
        // SAFETY (edition 2021): single-threaded within this lock, and
        // restored before it is released.
        std::env::set_var(REGION_ENV, "/tmp/lunalux-test-clock");
        assert_eq!(region_path(), PathBuf::from("/tmp/lunalux-test-clock"));
        match previous {
            Some(value) => std::env::set_var(REGION_ENV, value),
            None => std::env::remove_var(REGION_ENV),
        }
    }

    /// An empty override is not a path — a shell that exported the
    /// variable without a value must not send the clock to the current
    /// directory.
    #[test]
    fn an_empty_override_falls_back_to_the_platform_path() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os(REGION_ENV);
        std::env::set_var(REGION_ENV, "");
        assert!(region_path().ends_with(REGION_FILE));
        assert!(region_path().parent().is_some());
        match previous {
            Some(value) => std::env::set_var(REGION_ENV, value),
            None => std::env::remove_var(REGION_ENV),
        }
    }

    fn env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }
}
