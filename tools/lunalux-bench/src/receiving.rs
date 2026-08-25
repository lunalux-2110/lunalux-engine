//! The one fact the status poller needs before it samples the wire: is
//! anything else on this machine already pulling packets off it?
//!
//! M4-06 introduced that question for a catalog Run (`App::measuring`), and
//! M4-04 added Watch beside it without ever wiring it in — Watch simply
//! never touched the flag, so the status poller kept joining the same
//! multicast groups at full rate underneath a live Watch (M4-16). A bool
//! that each new receiving feature has to remember to set and clear will
//! keep getting forgotten the same way, so this replaces it with a count
//! and a guard: acquiring [`Receiving::begin`] is the only way to make
//! [`Receiving::is_active`] true, and the guard's [`Drop`] is the only way
//! to make it false again, from whichever exit path a session takes — an
//! error, a Stop, a clean finish. A new receiving feature that borrows the
//! same [`Receiving`] handle and calls `begin()` around its own socket work
//! gets the pause by construction, not by remembering a second line.
//!
//! It is a count rather than a bool because a Run and a Watch are two
//! independent sessions that can be live at once (M4-14's viewer runs
//! alongside a Run's own visual check); either one ending must not
//! re-enable sampling while the other is still receiving.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// How many receiving sessions are live right now, shared between the app
/// and every module that opens one.
#[derive(Clone, Default)]
pub struct Receiving(Arc<AtomicUsize>);

impl Receiving {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one receiving session until the returned guard is
    /// dropped. Hold it for exactly as long as packets are actually being
    /// pulled off the wire — not the whole lifetime of a Run or a Watch,
    /// which also do HTTP-only work the status poller does not contend
    /// with.
    #[must_use]
    pub fn begin(&self) -> ReceivingGuard {
        self.0.fetch_add(1, Ordering::Relaxed);
        ReceivingGuard(Arc::clone(&self.0))
    }

    /// Is anything receiving right now? The status poller's only question.
    pub fn is_active(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }
}

/// Marks one receiving session as over when dropped — never by an explicit
/// call, so every exit path (including `?`) is covered without a matching
/// cleanup line at each one.
pub struct ReceivingGuard(Arc<AtomicUsize>);

impl Drop for ReceivingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_active_until_a_guard_is_taken() {
        let receiving = Receiving::new();
        assert!(!receiving.is_active());
        let guard = receiving.begin();
        assert!(receiving.is_active());
        drop(guard);
        assert!(!receiving.is_active());
    }

    #[test]
    fn one_session_ending_does_not_silence_another_still_live() {
        // The Run-and-Watch-at-once case this is a count for, not a bool.
        let receiving = Receiving::new();
        let run = receiving.begin();
        let watch = receiving.begin();
        assert!(receiving.is_active());
        drop(run);
        assert!(
            receiving.is_active(),
            "the watch is still live — sampling must stay paused"
        );
        drop(watch);
        assert!(!receiving.is_active());
    }
}
