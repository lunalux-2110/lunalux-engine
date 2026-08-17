//! The Darwin symbols and constants `libc` does not expose.
//!
//! Every declaration here is a stable libSystem export or a fixed kernel
//! ABI constant, cited to the header it comes from so a reader can check it
//! against `/usr/include` (or the Xcode SDK) without trusting this comment.
//! Nothing is invented; where `libc` already has an item we use `libc`'s.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

/// `qos_class_t` — `<sys/qos.h>`. The values are the enum constants from
/// that header, not derived.
#[allow(non_camel_case_types)]
pub type qos_class_t = c_uint;

/// `QOS_CLASS_USER_INTERACTIVE` — the highest class a process may request
/// for itself. `<sys/qos.h>`.
pub const QOS_CLASS_USER_INTERACTIVE: qos_class_t = 0x21;
/// `QOS_CLASS_USER_INITIATED` — `<sys/qos.h>`.
pub const QOS_CLASS_USER_INITIATED: qos_class_t = 0x19;
/// `QOS_CLASS_DEFAULT` — `<sys/qos.h>`.
pub const QOS_CLASS_DEFAULT: qos_class_t = 0x15;
/// `QOS_CLASS_UTILITY` — `<sys/qos.h>`.
pub const QOS_CLASS_UTILITY: qos_class_t = 0x11;
/// `QOS_CLASS_BACKGROUND` — `<sys/qos.h>`.
pub const QOS_CLASS_BACKGROUND: qos_class_t = 0x09;
/// `QOS_CLASS_UNSPECIFIED` — `<sys/qos.h>`. What a thread reports when it
/// has no QoS annotation at all, which is also what a real-time
/// (time-constraint) thread must be.
pub const QOS_CLASS_UNSPECIFIED: qos_class_t = 0x00;

/// `THREAD_TIME_CONSTRAINT_POLICY` — `<mach/thread_policy.h>`. The real-time
/// scheduling flavor; `libc` provides the matching
/// [`libc::thread_time_constraint_policy`] struct but not the flavor id.
pub const THREAD_TIME_CONSTRAINT_POLICY: libc::thread_policy_flavor_t = 2;

/// `THREAD_TIME_CONSTRAINT_POLICY_COUNT` — `<mach/thread_policy.h>`:
/// `sizeof(struct thread_time_constraint_policy) / sizeof(integer_t)`, i.e.
/// the struct's four 32-bit fields.
pub const THREAD_TIME_CONSTRAINT_POLICY_COUNT: libc::mach_msg_type_number_t = 4;

/// `SCM_TIMESTAMP_MONOTONIC` — `<sys/socket.h>` (Darwin only; there is no
/// POSIX or Linux equivalent). `libc` exposes the `SO_TIMESTAMP_MONOTONIC`
/// socket option but not the control-message type it produces.
pub const SCM_TIMESTAMP_MONOTONIC: c_int = 0x04;

/// `struct mach_timebase_info` — `<mach/mach_time.h>`.
///
/// Declared here rather than used from `libc`, which deprecated its whole
/// `mach_*` surface in favour of the `mach2` crate. Taking a dependency to
/// obtain four `extern` declarations of stable libSystem symbols is the
/// wrong side of the project's dependency policy (conventions.md), so the
/// declarations live here with the rest of the Darwin ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MachTimebaseInfo {
    pub numer: u32,
    pub denom: u32,
}

extern "C" {
    /// `mach_absolute_time(3)` — the raw tick counter.
    pub fn mach_absolute_time() -> u64;

    /// `mach_timebase_info(3)` — the tick↔nanosecond ratio.
    pub fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;

    /// `mach_thread_self(3)` — a send right to the calling thread's port.
    /// The caller owns the right and must release it with
    /// [`mach_port_deallocate`].
    pub fn mach_thread_self() -> libc::mach_port_t;

    /// `mach_task_self(3)` — the calling task's own port.
    pub fn mach_task_self() -> libc::mach_port_t;

    /// `mach_port_deallocate(3)` — releases a send right.
    pub fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;

    /// `mach_wait_until(2)` — blocks until `deadline`, expressed in
    /// `mach_absolute_time` units. The only macOS API that takes an
    /// *absolute* deadline rather than a relative duration, which is what a
    /// paced sender actually wants.
    pub fn mach_wait_until(deadline: u64) -> libc::kern_return_t;

    /// `clock_gettime_nsec_np(3)` — Darwin's single-value clock read: no
    /// `struct timespec` to fill, so it is the cheapest way to get
    /// nanoseconds out of a `clockid_t`.
    pub fn clock_gettime_nsec_np(clock_id: libc::clockid_t) -> u64;

    /// `pthread_set_qos_class_self_np(3)` — sets the calling thread's QoS
    /// class. `relative_priority` must be <= 0. Returns 0 or an errno.
    pub fn pthread_set_qos_class_self_np(qos_class: qos_class_t, relative_priority: c_int)
        -> c_int;

    /// `pthread_get_qos_class_np(3)` — reads back what actually stuck,
    /// which is the point of using it here.
    pub fn pthread_get_qos_class_np(
        thread: libc::pthread_t,
        qos_class: *mut qos_class_t,
        relative_priority: *mut c_int,
    ) -> c_int;

    /// `mach_error_string(3)` — turns a `kern_return_t` into the same text
    /// the OS uses, so this tool never has to guess at Mach error numbers.
    pub fn mach_error_string(error_value: libc::mach_error_t) -> *const c_char;
}

/// Human-readable form of a Mach return code, via [`mach_error_string`].
pub fn kern_return_str(kr: libc::kern_return_t) -> String {
    // SAFETY: `mach_error_string` is a pure lookup that accepts any int and
    // returns a pointer to a static, NUL-terminated string in libSystem
    // (never null). We only read it, and copy before returning.
    let text = unsafe {
        let p = mach_error_string(kr);
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };
    if text.is_empty() {
        format!("kern_return_t {kr}")
    } else {
        format!("{text} ({kr})")
    }
}

/// Name for a `qos_class_t` value, for reporting what a thread ended up at.
pub fn qos_class_name(q: qos_class_t) -> &'static str {
    match q {
        QOS_CLASS_USER_INTERACTIVE => "user-interactive",
        QOS_CLASS_USER_INITIATED => "user-initiated",
        QOS_CLASS_DEFAULT => "default",
        QOS_CLASS_UTILITY => "utility",
        QOS_CLASS_BACKGROUND => "background",
        QOS_CLASS_UNSPECIFIED => "unspecified",
        _ => "unknown",
    }
}

/// Reads a string `sysctl` by name, e.g. `hw.model`. `None` when the name
/// does not exist on this kernel.
pub fn sysctl_string(name: &str) -> Option<String> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut len: usize = 0;
    // SAFETY: the two-call sysctlbyname idiom. First call passes a null
    // output pointer, which asks the kernel only for the required size.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has exactly the `len` bytes the kernel just asked for,
    // and `len` is updated in place to what was actually written.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

/// Reads an integer `sysctl` by name, accepting both 32- and 64-bit values
/// (`hw.ncpu` is an `int`, `hw.memsize` is a `uint64_t`).
pub fn sysctl_int(name: &str) -> Option<i64> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut value: u64 = 0;
    let mut len: usize = std::mem::size_of::<u64>();
    // SAFETY: `value` is an 8-byte destination and `len` says so; the
    // kernel writes at most `len` bytes and reports how many.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut u64 as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    match len {
        4 => Some((value as u32) as i64),
        8 => Some(value as i64),
        _ => None,
    }
}

/// 1/5/15-minute load averages via `getloadavg(3)`.
pub fn load_average() -> Option<[f64; 3]> {
    let mut avg = [0.0f64; 3];
    // SAFETY: `getloadavg` writes at most `nelem` doubles into the buffer;
    // we pass exactly the length of a 3-element array.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
    if n == 3 {
        Some(avg)
    } else {
        None
    }
}

/// `CLOCK_THREAD_CPUTIME_ID` for the calling thread, in nanoseconds.
///
/// Used to report how much CPU a pacing strategy burns — the number that
/// separates "holds the cadence" from "holds the cadence by spinning a
/// whole core".
pub fn thread_cpu_time_ns() -> u64 {
    // SAFETY: `clock_gettime_nsec_np` takes a clock id by value and returns
    // a scalar; no pointers involved.
    unsafe { clock_gettime_nsec_np(libc::CLOCK_THREAD_CPUTIME_ID) }
}
