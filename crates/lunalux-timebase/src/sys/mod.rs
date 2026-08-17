//! Platform raw-clock backends.
//!
//! Each backend exposes one `now_ns() -> u64`: nanoseconds since an
//! arbitrary, per-process origin, monotonic, never wall clock and never
//! NTP-disciplined. See the crate-level docs for why that distinction
//! matters on Darwin.

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
pub use darwin::now_ns;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::now_ns;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!(
    "lunalux-timebase has no raw-clock backend for this target; add one \
     (see sys/darwin.rs and sys/linux.rs for the pattern) before porting \
     SystemTimeBase here."
);
