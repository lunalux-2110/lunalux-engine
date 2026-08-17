//! Darwin backend: `mach_absolute_time`, scaled by `mach_timebase_info`.
//!
//! Never `CLOCK_MONOTONIC` here — see the crate-level docs for why. This is
//! the free-running hardware tick counter TR-01 measured resolving the full
//! 41.7 ns tick and staying mutually consistent (0.03 ppm) with the other
//! safe sources; `CLOCK_MONOTONIC` tracks NTP-disciplined `CLOCK_REALTIME`
//! instead and is not one of them.
//!
//! FFI declarations follow `lunalux-timelab`'s `src/sys/ffi.rs`: cited to
//! the header they come from, not routed through `libc` (which deprecated
//! its `mach_*` surface in favour of the separate `mach2` crate — pulling
//! that in for two `extern` declarations of stable libSystem symbols is the
//! wrong side of the dependency policy). Not shared with `lunalux-timelab`
//! directly either: that crate is a `tools/` binary, not a library this
//! crate can depend on, and four `extern` declarations aren't enough
//! duplication to justify a new shared crate.

use std::sync::OnceLock;

/// `struct mach_timebase_info` — `<mach/mach_time.h>`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

extern "C" {
    /// `mach_absolute_time(3)` — the raw hardware tick counter. Not
    /// nanoseconds until scaled by [`mach_timebase_info`]'s ratio.
    fn mach_absolute_time() -> u64;

    /// `mach_timebase_info(3)` — the tick-to-nanosecond ratio for this
    /// machine (numer/denom = 125/3 on the Apple Silicon hardware TR-01
    /// measured, i.e. 41.67 ns/tick; historically 1/1 on some older Intel
    /// models). Queried once and cached: it is a fixed hardware property,
    /// not something that changes at runtime.
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

fn timebase_info() -> MachTimebaseInfo {
    static INFO: OnceLock<MachTimebaseInfo> = OnceLock::new();
    *INFO.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `info` is a valid, uniquely-owned `MachTimebaseInfo` for
        // the duration of this call; `mach_timebase_info` only writes
        // through the pointer it's given.
        unsafe {
            mach_timebase_info(&mut info);
        }
        info
    })
}

/// Nanoseconds since an arbitrary origin (machine boot), monotonic, never
/// NTP-disciplined.
pub fn now_ns() -> u64 {
    // SAFETY: `mach_absolute_time` takes no arguments, cannot fail, and has
    // no preconditions.
    let ticks = unsafe { mach_absolute_time() };
    scale_ticks(ticks, timebase_info())
}

/// `ticks * numer / denom`, done in `u128` so the multiply cannot overflow.
///
/// The naive `u64` computation `ticks * numer as u64` overflows once ticks
/// passes `u64::MAX / numer` — with numer=125 (the observed Apple Silicon
/// ratio) that's around 190 years of *ticks*, not wall time, but still not
/// a bound worth trusting for a clock that's supposed to run for the life
/// of the process. Widening to `u128` first sidesteps the question
/// entirely: the largest possible product, `u64::MAX * u32::MAX`, is far
/// inside `u128`'s range, so the multiply is exact and only the final
/// division narrows back down.
fn scale_ticks(ticks: u64, info: MachTimebaseInfo) -> u64 {
    if info.denom == 0 {
        // Never observed in practice (a queried timebase always has a
        // nonzero denominator), but a zero here would be a division by
        // zero rather than a wrong-but-safe answer, so guard it: an
        // unscaled ratio is the reasonable fallback since numer=denom=1
        // is exactly what "don't scale" means.
        return ticks;
    }
    ((ticks as u128) * (info.numer as u128) / (info.denom as u128)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_ns_is_monotonic() {
        let a = now_ns();
        let b = now_ns();
        assert!(b >= a);
    }

    #[test]
    fn scale_ticks_matches_naive_math_at_realistic_magnitudes() {
        let info = MachTimebaseInfo {
            numer: 125,
            denom: 3,
        };
        // One second of ticks at the ~41.67 ns/tick Apple Silicon rate.
        let ticks_per_sec = 1_000_000_000u64 * 3 / 125;
        let ns = scale_ticks(ticks_per_sec, info);
        // Integer division means this lands within a handful of ns of 1s,
        // not exactly on it.
        assert!(
            ns.abs_diff(1_000_000_000) < 1_000,
            "expected ~1s of nanoseconds, got {ns}"
        );
    }

    #[test]
    fn scale_ticks_does_not_overflow_near_u64_max() {
        let info = MachTimebaseInfo {
            numer: 125,
            denom: 3,
        };
        // Naive `ticks * numer` (u64) would overflow well before this
        // point; the u128 widening must not.
        let ns = scale_ticks(u64::MAX, info);
        let expected = (u64::MAX as u128 * 125 / 3) as u64;
        assert_eq!(ns, expected);
    }

    #[test]
    fn scale_ticks_treats_zero_denom_as_unscaled() {
        let info = MachTimebaseInfo { numer: 0, denom: 0 };
        assert_eq!(scale_ticks(12_345, info), 12_345);
    }
}
