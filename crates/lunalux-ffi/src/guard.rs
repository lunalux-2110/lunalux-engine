//! `catch_unwind` at the boundary, in one place.
//!
//! Unwinding a Rust panic into C is undefined behaviour, so every
//! `extern "C"` entry point in this crate stops one. The recon called this
//! out precisely because it is mechanical: *"this is the kind of thing that
//! is easy to leave off the twentieth function."* Making it a helper that
//! returns the panic's message means the entry points read the same way and
//! a missing one is visible.
//!
//! There is a test in `tests/c_abi.rs` that no `extern "C"` function in this
//! crate is written without it.

use std::panic::{catch_unwind, AssertUnwindSafe};

/// Run `body`, turning a panic into its message.
///
/// `AssertUnwindSafe` is load-bearing and deliberate: the handles this
/// crate passes around are not `UnwindSafe` (a `Mutex` is not, by design,
/// because a panic can leave a guarded value half-updated). Here that is
/// the right trade — the alternative to catching is undefined behaviour,
/// and the engine state a caught panic can leave behind is a session list,
/// which stays consistent. See [`crate::engine::lock`] on poisoning.
pub(crate) fn catch<T>(body: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(body)).map_err(|payload| {
        let what = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string());
        format!("panic caught at the C boundary: {what}")
    })
}
