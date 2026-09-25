//! Return codes, and the thread-local last-error string behind them.
//!
//! The O-01 recon named this the first of three things that did not cross
//! the boundary cleanly in the spike: *"Errors collapse to an `int`, and
//! they must not. OBS should log why a receiver would not start — that is
//! the whole operator experience when someone types the wrong NIC name."*
//!
//! So every entry point that can fail does two things: it returns a coarse
//! code the caller can branch on, and it stores the full `Display` of the
//! real error where [`lunalux_last_error`] can find it. The pairing is the
//! standard C shape (`errno` + `strerror`, `SSL_get_error` +
//! `ERR_error_string`) and costs one `RefCell<CString>` per thread.

use std::cell::RefCell;
use std::ffi::{c_char, CString};

/// Success.
pub const LL_OK: i32 = 0;

/// No frame was waiting. Not an error: an async source's tick that finds an
/// empty queue simply returns, which is the normal case at any tick rate
/// above the stream rate.
pub const LL_AGAIN: i32 = 1;

/// A required pointer argument was null.
pub const LL_ERR_NULL_ARG: i32 = -1;

/// The SDP text could not be parsed, or was not UTF-8.
pub const LL_ERR_SDP: i32 = -2;

/// The SDP parsed, but describes a stream this receiver cannot take
/// (not video, unsupported sampling or depth, inactive port, …).
pub const LL_ERR_CONFIG: i32 = -3;

/// The configuration was fine but the session would not start: no such
/// interface, the group was refused, permission denied.
pub const LL_ERR_OPEN: i32 = -4;

/// A compressed essence was asked for and could not be had (OBS-10): no
/// codec plugin answers to it in the codec directory, the one that does
/// cannot encode (or decode), or it refused this configuration — a chroma
/// or depth it does not do, a geometry it will not take. The sentence in
/// [`lunalux_last_error`] names which, and what loaded instead.
///
/// Its own code rather than [`LL_ERR_CONFIG`] because the fix is somewhere
/// else: a configuration error is fixed in the host's settings, and this
/// one is usually fixed by installing a plugin.
pub const LL_ERR_CODEC: i32 = -6;

/// A Rust panic was caught at the boundary. Unwinding into C is undefined
/// behaviour, so every entry point stops one here; seeing this code means a
/// bug in the engine, not bad input.
pub const LL_ERR_PANIC: i32 = -5;

thread_local! {
    /// The last error reported on *this* thread. Thread-local because OBS
    /// calls us from at least the UI thread and the video thread, and a
    /// shared slot would let one thread's failure be read as the other's.
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

/// Record `message` as this thread's last error and return `code`, so a
/// failing entry point is one `return set_error(...)`.
pub(crate) fn set_error(code: i32, message: impl AsRef<str>) -> i32 {
    // A NUL inside an error message is not worth failing over: keep the
    // part before it rather than losing the whole message.
    let text = message.as_ref();
    let truncated = match text.find('\0') {
        Some(nul) => &text[..nul],
        None => text,
    };
    let owned = CString::new(truncated).unwrap_or_default();
    LAST_ERROR.with(|slot| *slot.borrow_mut() = owned);
    code
}

/// Clear this thread's last error. Called on the success path so a stale
/// message from an earlier failure cannot be read as current.
pub(crate) fn clear_error() {
    LAST_ERROR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if !slot.as_bytes().is_empty() {
            *slot = CString::default();
        }
    });
}

/// Why the last call on this thread failed.
///
/// # Safety
///
/// The returned pointer is owned by this thread's error slot and is valid
/// until the next LunaLux call **on the same thread**. Copy it if you need
/// to keep it. Never null: a thread that has not failed yet reads the empty
/// string.
#[no_mangle]
pub extern "C" fn lunalux_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| slot.borrow().as_ptr())
}
