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

use crate::error::{clear_error, set_error, LL_ERR_NULL_ARG, LL_ERR_OPEN, LL_ERR_PANIC};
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

/// Create an engine whose media clock is **this machine's PTP clock**.
///
/// ADR 0030 §7: every tool reads the one clock the machine's PTP service
/// keeps locked, and runs no follower of its own. This engine's senders
/// therefore stamp RTP timestamps traceable to the house grandmaster, and
/// [`lunalux_sender_describe`](crate::sender::lunalux_sender_describe)
/// declares `a=ts-refclk:ptp=…` for them — but **only while the service
/// really is locked**. An unlocked or acquiring service declares
/// `localmac`, honestly, without the caller having to ask (ADR 0027 §5).
///
/// Returns **null when this machine has no PTP service running**, with the
/// reason in [`lunalux_last_error`](crate::error::lunalux_last_error).
/// That is the ordinary state of a machine nobody has switched PTP on for,
/// and a caller is expected to fall back to [`lunalux_engine_new`] and say
/// so — never to open a PTP port of its own (ADR 0030 §1).
///
/// A process may hold this **and** a system-clock engine at once: the
/// clock belongs to the transmission, and a plugin receiving on one while
/// sending on the other is an ordinary thing to want.
#[no_mangle]
pub extern "C" fn lunalux_engine_new_on_host_clock() -> *mut LlEngine {
    let made = guard::catch(|| match lunalux_ptp_clock::HostClock::open() {
        Ok(clock) => {
            // `read` and not just `open`: a region left behind by a
            // service that was killed still maps and still carries its
            // last estimate, and sending on it would be declaring a lock
            // to a grandmaster nobody is talking to any more.
            if let Err(stale) = clock.read() {
                return Err(stale.to_string());
            }
            let timebase: Arc<dyn TimeBase> = Arc::new(clock.timebase());
            Ok(Box::into_raw(Box::new(LlEngine {
                inner: Arc::new(Mutex::new(Engine::new(timebase))),
            })))
        }
        Err(e) => Err(e.to_string()),
    });
    match made {
        Ok(Ok(ptr)) => {
            clear_error();
            ptr
        }
        Ok(Err(message)) => {
            set_error(LL_ERR_OPEN, message);
            std::ptr::null_mut()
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

/// This engine's clock, now, in nanoseconds (LAT-02).
///
/// The clock every stamp this engine hands out is on —
/// [`LlVideoFrame::arrival_ns`](crate::receiver::LlVideoFrame) among them.
/// Its origin is arbitrary, so a reading means nothing alone; what it is
/// for is relating those stamps to a host's own clock. Read the host clock,
/// this, and the host clock again, and the offset between the two clocks is
/// known to within the gap — which is how a host measures how long a frame
/// took from its first packet to the host's own hands.
///
/// Writes the reading to `*out` and returns [`LL_OK`](crate::error::LL_OK).
///
/// # Safety
///
/// `engine` must be a live handle from [`lunalux_engine_new`] or
/// [`lunalux_engine_new_on_host_clock`]; `out` must be writable.
#[no_mangle]
pub unsafe extern "C" fn lunalux_engine_now_ns(engine: *const LlEngine, out: *mut i64) -> i32 {
    if engine.is_null() {
        return null_arg("engine");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*engine };
    match guard::catch(|| lock(&handle.inner).timebase().now().0) {
        Ok(now) => {
            clear_error();
            // SAFETY: `out` checked non-null above.
            unsafe { *out = now };
            crate::error::LL_OK
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// Free a string this library returned (`lunalux_interface_list`).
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

/// Which engine this is: the `git describe` string of the build a host
/// linked — the same form LunaLux Bench reports on `/api/status`, e.g.
/// `v0.3.0-144-gd6fddb4` — so a host can show both and a person can see
/// whether they agree.
///
/// Never null, and never to be freed: the string lives as long as the
/// library does. It is fixed when this library is built, so a host linked
/// against a stale build says so.
#[no_mangle]
pub extern "C" fn lunalux_version() -> *const std::ffi::c_char {
    static VERSION: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
    guard::catch(|| {
        VERSION
            .get_or_init(|| std::ffi::CString::new(lunalux_log::BUILD).unwrap_or_default())
            .as_ptr()
    })
    // Never null, as promised: after a panic, the empty string.
    .unwrap_or(c"".as_ptr())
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
