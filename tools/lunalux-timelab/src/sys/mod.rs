//! The macOS layer: raw clock reads, thread priority, machine identity.
//!
//! Everything platform-specific lives here so the subcommands above read as
//! experiment design rather than FFI. macOS-only by construction — the
//! whole point of TR-01 is to characterize *this* platform.

pub mod clock;
pub mod ffi;
pub mod machine;
pub mod priority;
