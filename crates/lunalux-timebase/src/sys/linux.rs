//! Linux backend: `clock_gettime(CLOCK_MONOTONIC_RAW)`.
//!
//! `CLOCK_MONOTONIC_RAW` is Linux's "no NTP frequency correction" clock —
//! the same safe-source category as Darwin's `mach_absolute_time`
//! (`CLOCK_MONOTONIC_RAW` was one of the three sources TR-01 found mutually
//! consistent to 0.03 ppm). Plain `CLOCK_MONOTONIC` is disciplined and is
//! the hazard this crate exists to avoid; see the crate-level docs.

/// Nanoseconds since an arbitrary origin (typically boot), monotonic, never
/// NTP-disciplined.
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, uniquely-owned `timespec` for the duration
    // of this call. `CLOCK_MONOTONIC_RAW` has been available since Linux
    // 2.6.28 and `clock_gettime` cannot fail for a valid clock id and a
    // writable destination.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts);
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000) + ts.tv_nsec as u64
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
}
