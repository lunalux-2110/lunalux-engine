//! The engine handle: one `Engine`, locked, shared by every handle cut from
//! it.
//!
//! Two decisions live here, and both come straight out of the O-01 recon.
//!
//! **The lock is on this side of the boundary.** `Engine::add_receiver` and
//! `Engine::stop_session` take `&mut self`, and OBS calls a source from at
//! least the UI thread (properties, create, destroy) and the video thread
//! (tick). The recon's note 1 is explicit that the `Mutex` *"belongs on the
//! FFI side, not in `lunalux-stream`, so the engine's
//! single-threaded-control-plane contract is not changed to suit one
//! consumer."* Nothing on the frame path takes this lock — see
//! [`crate::receiver`].
//!
//! **A receiver keeps its engine alive.** C has no borrow checker to stop
//! `lunalux_engine_free` being called while a receiver handle is still out,
//! and a receiver whose engine had been dropped would be a use-after-free.
//! So both handles hold an `Arc`, freeing the engine handle shuts its
//! sessions down but does not deallocate, and the last handle to go drops
//! the `Engine`. Order of frees stops being a correctness question.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use lunalux_stream::Engine;
use lunalux_timebase::{SystemTimeBase, TimeBase};

use crate::error::{clear_error, set_error, LL_ERR_NULL_ARG, LL_ERR_PANIC};
use crate::guard;

/// The shared engine, as both handle types hold it.
pub(crate) type SharedEngine = Arc<Mutex<Engine>>;

/// Lock the engine, recovering from a poisoned mutex.
///
/// A panic inside the control plane while the lock was held would poison
/// it, and refusing every subsequent call would turn one caught panic into
/// a permanently dead plugin. `Engine`'s own state is a list of sessions
/// and a counter — a panic mid-`add_receiver` leaves it consistent enough
/// to keep using, and the caller already learned about the panic through
/// [`LL_ERR_PANIC`].
pub(crate) fn lock(engine: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    engine
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// An opaque engine handle, as C sees it.
///
/// Deliberately **not** `repr(C)`: C only ever holds the pointer and hands
/// it back, so `cbindgen` emits a forward declaration and the layout stays
/// Rust's business. A `repr(C)` handle would put an `Arc<Mutex<Engine>>` in
/// the header as a struct C could try to read, which is exactly the
/// ownership mistake the token pattern exists to prevent.
pub struct LlEngine {
    inner: SharedEngine,
}

impl LlEngine {
    pub(crate) fn shared(&self) -> &SharedEngine {
        &self.inner
    }
}

/// Create an engine on the system clock.
///
/// Returns null only if allocating it panicked. Free it with
/// [`lunalux_engine_free`].
#[no_mangle]
pub extern "C" fn lunalux_engine_new() -> *mut LlEngine {
    let made = guard::catch(|| {
        let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
        Box::into_raw(Box::new(LlEngine {
            inner: Arc::new(Mutex::new(Engine::new(timebase))),
        }))
    });
    match made {
        Ok(ptr) => {
            clear_error();
            ptr
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Stop every session this engine owns and release the handle.
///
/// Safe to call with receiver handles still outstanding: their sessions are
/// stopped, their queued frames stay readable, and the `Engine` itself is
/// deallocated by whichever handle goes last. Null is a no-op.
///
/// # Safety
///
/// `engine` must be a pointer from [`lunalux_engine_new`] that has not
/// already been freed, and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_engine_free(engine: *mut LlEngine) {
    if engine.is_null() {
        return;
    }
    // SAFETY: the caller contract above — this is the pointer
    // `lunalux_engine_new` boxed, handed back exactly once.
    let owned = unsafe { Box::from_raw(engine) };
    let _ = guard::catch(|| {
        lock(&owned.inner).shutdown();
    });
    clear_error();
}

/// Free a string this library returned (`lunalux_interface_names`).
///
/// # Safety
///
/// `text` must be a pointer this library returned and has not already been
/// freed. Null is a no-op.
#[no_mangle]
pub unsafe extern "C" fn lunalux_string_free(text: *mut std::ffi::c_char) {
    if text.is_null() {
        return;
    }
    // SAFETY: the caller contract above. Every string this library hands
    // out is a `CString::into_raw`, so this is its matching `from_raw`.
    drop(unsafe { std::ffi::CString::from_raw(text) });
}

/// Reject a null handle with a named argument, uniformly.
pub(crate) fn null_arg(what: &str) -> i32 {
    set_error(LL_ERR_NULL_ARG, format!("{what} must not be null"))
}

/// `*mut c_void` round-trip for the frame token; kept here so both sides of
/// the cast are in one place.
pub(crate) fn into_token<T>(value: T) -> *mut c_void {
    Box::into_raw(Box::new(value)).cast::<c_void>()
}
