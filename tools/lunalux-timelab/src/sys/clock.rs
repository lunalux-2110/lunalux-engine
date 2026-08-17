//! Every clock a macOS process can read, behind one enum.
//!
//! macOS APIs consulted (all libSystem; the descriptions are from the man
//! pages, the *numbers* come from measurement — nothing here asserts a
//! characteristic this tool has not measured):
//!
//! - `mach_absolute_time(3)`: monotonically increasing tick counter. Its
//!   unit is *not* nanoseconds in general; `mach_timebase_info(3)` gives
//!   the `numer/denom` ratio that converts ticks to nanoseconds. Does not
//!   advance while the machine is asleep.
//! - `mach_timebase_info(3)`: the tick↔nanosecond ratio, fixed for the life
//!   of the boot. `denom/numer` also gives the counter frequency, and hence
//!   a *nominal* resolution to compare the measured one against.
//! - `clock_gettime(2)` with `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_RAW`,
//!   `CLOCK_UPTIME_RAW`, `CLOCK_REALTIME`. Per the Darwin man page:
//!   `CLOCK_MONOTONIC` increments monotonically and keeps incrementing
//!   while the system is asleep; `CLOCK_MONOTONIC_RAW` is like it but is
//!   not adjusted by frequency or time corrections; `CLOCK_UPTIME_RAW` is
//!   `CLOCK_MONOTONIC_RAW` minus time spent asleep; `CLOCK_REALTIME` is the
//!   settable wall clock.
//! - `clock_gettime_nsec_np(3)`: Darwin-only single-value form of the
//!   above — returns `uint64_t` nanoseconds instead of filling a
//!   `struct timespec`, so it is the cheapest read available.
//! - `std::time::Instant`: not an OS API, but the clock `lunalux-timebase`
//!   currently hands the whole engine. Included so we measure what we
//!   actually ship, not what we assume std does.

use std::hint::black_box;
use std::sync::OnceLock;
use std::time::Instant;

use super::ffi;

/// The `mach_absolute_time` tick↔nanosecond ratio: `ns = ticks * numer / denom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachTimebase {
    pub numer: u32,
    pub denom: u32,
}

impl MachTimebase {
    /// Reads (and caches) the boot-fixed timebase.
    pub fn get() -> MachTimebase {
        static CACHE: OnceLock<MachTimebase> = OnceLock::new();
        *CACHE.get_or_init(|| {
            let mut info = ffi::MachTimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: `mach_timebase_info` fills the two-`u32` struct we
            // hand it and touches nothing else. It cannot fail on a booted
            // system, but we fall back to 1/1 rather than trust that.
            let rc = unsafe { ffi::mach_timebase_info(&mut info) };
            if rc != 0 || info.numer == 0 || info.denom == 0 {
                MachTimebase { numer: 1, denom: 1 }
            } else {
                MachTimebase {
                    numer: info.numer,
                    denom: info.denom,
                }
            }
        })
    }

    /// True when a tick already *is* a nanosecond, so conversion is free.
    pub fn is_identity(&self) -> bool {
        self.numer == self.denom
    }

    /// Ticks to nanoseconds. `u128` intermediate so a multi-day tick count
    /// times `numer` cannot overflow.
    pub fn ticks_to_ns(&self, ticks: u64) -> u64 {
        if self.is_identity() {
            return ticks;
        }
        ((ticks as u128 * self.numer as u128) / self.denom as u128) as u64
    }

    /// Nanoseconds to ticks, rounding to nearest.
    pub fn ns_to_ticks(&self, ns: u64) -> u64 {
        if self.is_identity() {
            return ns;
        }
        let num = ns as u128 * self.denom as u128;
        let den = self.numer as u128;
        ((num + den / 2) / den) as u64
    }

    /// The counter period in nanoseconds — the finest increment the
    /// hardware can represent, against which the measured resolution is
    /// compared.
    pub fn tick_ns(&self) -> f64 {
        self.numer as f64 / self.denom as f64
    }
}

/// Reads `mach_absolute_time()` — the reference clock for everything this
/// tool measures against itself.
#[inline]
pub fn mach_now() -> u64 {
    // SAFETY: no arguments, no pointers; returns a scalar tick count.
    unsafe { ffi::mach_absolute_time() }
}

/// One readable clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSource {
    /// `mach_absolute_time()`, in ticks.
    MachAbsolute,
    /// `clock_gettime(CLOCK_MONOTONIC)`.
    Monotonic,
    /// `clock_gettime(CLOCK_MONOTONIC_RAW)`.
    MonotonicRaw,
    /// `clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)` — same clock as
    /// [`ClockSource::MonotonicRaw`], cheaper call shape. Measured
    /// separately precisely to price that difference.
    MonotonicRawNsNp,
    /// `clock_gettime(CLOCK_UPTIME_RAW)`.
    UptimeRaw,
    /// `clock_gettime(CLOCK_REALTIME)` — the settable wall clock.
    Realtime,
    /// `std::time::Instant`, measured as nanoseconds since a process-global
    /// origin. What `lunalux-timebase::SystemTimeBase` uses today.
    StdInstant,
}

impl ClockSource {
    /// Every clock, in the order reports list them.
    pub const ALL: [ClockSource; 7] = [
        ClockSource::MachAbsolute,
        ClockSource::Monotonic,
        ClockSource::MonotonicRaw,
        ClockSource::MonotonicRawNsNp,
        ClockSource::UptimeRaw,
        ClockSource::Realtime,
        ClockSource::StdInstant,
    ];

    /// Stable identifier used in JSON output.
    pub fn name(self) -> &'static str {
        match self {
            ClockSource::MachAbsolute => "mach_absolute_time",
            ClockSource::Monotonic => "CLOCK_MONOTONIC",
            ClockSource::MonotonicRaw => "CLOCK_MONOTONIC_RAW",
            ClockSource::MonotonicRawNsNp => "CLOCK_MONOTONIC_RAW/nsec_np",
            ClockSource::UptimeRaw => "CLOCK_UPTIME_RAW",
            ClockSource::Realtime => "CLOCK_REALTIME",
            ClockSource::StdInstant => "std::time::Instant",
        }
    }

    /// The exact call this variant makes, for the report header.
    pub fn api(self) -> &'static str {
        match self {
            ClockSource::MachAbsolute => "mach_absolute_time()",
            ClockSource::Monotonic => "clock_gettime(CLOCK_MONOTONIC)",
            ClockSource::MonotonicRaw => "clock_gettime(CLOCK_MONOTONIC_RAW)",
            ClockSource::MonotonicRawNsNp => "clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW)",
            ClockSource::UptimeRaw => "clock_gettime(CLOCK_UPTIME_RAW)",
            ClockSource::Realtime => "clock_gettime(CLOCK_REALTIME)",
            ClockSource::StdInstant => "Instant::now().duration_since(origin)",
        }
    }

    /// Native unit of [`ClockSource::read_raw`].
    pub fn unit(self) -> &'static str {
        match self {
            ClockSource::MachAbsolute => "mach ticks",
            _ => "ns",
        }
    }

    /// Whether the API contract promises the value never goes backwards.
    /// `CLOCK_REALTIME` is the one that does not.
    pub fn is_monotonic(self) -> bool {
        !matches!(self, ClockSource::Realtime)
    }

    /// Reads the clock in its native unit — no conversion, so read-cost
    /// measurements price the OS call and nothing else.
    #[inline]
    pub fn read_raw(self) -> u64 {
        match self {
            ClockSource::MachAbsolute => mach_now(),
            ClockSource::Monotonic => timespec_ns(libc::CLOCK_MONOTONIC),
            ClockSource::MonotonicRaw => timespec_ns(libc::CLOCK_MONOTONIC_RAW),
            // SAFETY: scalar in, scalar out.
            ClockSource::MonotonicRawNsNp => unsafe {
                ffi::clock_gettime_nsec_np(libc::CLOCK_MONOTONIC_RAW)
            },
            ClockSource::UptimeRaw => timespec_ns(libc::CLOCK_UPTIME_RAW),
            ClockSource::Realtime => timespec_ns(libc::CLOCK_REALTIME),
            ClockSource::StdInstant => std_instant_ns(),
        }
    }

    /// Reads the clock in nanoseconds, converting mach ticks if needed.
    #[inline]
    pub fn read_ns(self) -> u64 {
        match self {
            ClockSource::MachAbsolute => MachTimebase::get().ticks_to_ns(mach_now()),
            other => other.read_raw(),
        }
    }

    /// The API's own statement of its resolution, where it makes one.
    /// Only the mach counter publishes this (via the timebase ratio); the
    /// `clock_gettime` family does not, so those are measured only.
    pub fn nominal_resolution_ns(self) -> Option<f64> {
        match self {
            ClockSource::MachAbsolute => Some(MachTimebase::get().tick_ns()),
            _ => None,
        }
    }
}

/// One `clock_gettime` read, flattened to nanoseconds.
#[inline]
fn timespec_ns(id: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes exactly one `struct timespec` through
    // the pointer we own here; the clock ids are libc constants.
    unsafe { libc::clock_gettime(id, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// `Instant` needs an origin to become a number; one per process.
#[inline]
fn std_instant_ns() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_nanos() as u64
}

/// Runs `reads` back-to-back reads of `source` and returns them, for
/// resolution analysis. `black_box` keeps the optimizer from hoisting or
/// eliding calls it might otherwise consider pure.
pub fn sample_consecutive(source: ClockSource, reads: usize) -> Vec<u64> {
    let mut out = Vec::with_capacity(reads);
    for _ in 0..reads {
        out.push(black_box(source.read_raw()));
    }
    out
}

/// Per-call read cost in nanoseconds, one figure per batch of `batch`
/// reads.
///
/// Cost is measured in batches rather than as consecutive-read deltas
/// because a single delta cannot separate call cost from counter
/// granularity: on a counter coarser than the call, every delta is a
/// multiple of the tick. `mach_absolute_time` brackets each batch, adding
/// two reads' worth of overhead spread across `batch` calls — negligible at
/// the default batch size, and the same for every clock measured.
pub fn measure_read_cost(
    source: ClockSource,
    batches: usize,
    batch: usize,
    warmup_batches: usize,
) -> Vec<f64> {
    let tb = MachTimebase::get();
    let mut costs = Vec::with_capacity(batches);
    for i in 0..(warmup_batches + batches) {
        let t0 = mach_now();
        for _ in 0..batch {
            black_box(source.read_raw());
        }
        let t1 = mach_now();
        if i >= warmup_batches {
            let ns = tb.ticks_to_ns(t1.wrapping_sub(t0)) as f64;
            costs.push(ns / batch as f64);
        }
    }
    costs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timebase_is_self_consistent() {
        let tb = MachTimebase::get();
        assert!(tb.numer > 0 && tb.denom > 0);
        // Round-tripping a second must land within one tick.
        let ticks = tb.ns_to_ticks(1_000_000_000);
        let back = tb.ticks_to_ns(ticks) as i64;
        assert!((back - 1_000_000_000).abs() <= tb.tick_ns().ceil() as i64);
    }

    #[test]
    fn identity_timebase_is_a_no_op() {
        let tb = MachTimebase { numer: 1, denom: 1 };
        assert!(tb.is_identity());
        assert_eq!(tb.ticks_to_ns(12_345), 12_345);
        assert_eq!(tb.ns_to_ticks(12_345), 12_345);
    }

    #[test]
    fn apple_silicon_style_timebase_converts() {
        // 24 MHz counter: 125/3 ns per tick.
        let tb = MachTimebase {
            numer: 125,
            denom: 3,
        };
        assert_eq!(tb.ticks_to_ns(24_000_000), 1_000_000_000);
        assert_eq!(tb.ns_to_ticks(1_000_000_000), 24_000_000);
        assert!((tb.tick_ns() - 41.6667).abs() < 0.001);
    }

    #[test]
    fn every_monotonic_clock_never_goes_backwards() {
        for source in ClockSource::ALL {
            if !source.is_monotonic() {
                continue;
            }
            let readings = sample_consecutive(source, 1_000);
            assert!(
                readings.windows(2).all(|w| w[1] >= w[0]),
                "{} went backwards",
                source.name()
            );
        }
    }

    #[test]
    fn clocks_advance_over_a_sleep() {
        for source in ClockSource::ALL {
            let a = source.read_ns();
            std::thread::sleep(std::time::Duration::from_millis(5));
            let b = source.read_ns();
            assert!(b > a, "{} did not advance", source.name());
        }
    }

    #[test]
    fn read_cost_is_positive_and_finite() {
        let costs = measure_read_cost(ClockSource::MachAbsolute, 8, 256, 2);
        assert_eq!(costs.len(), 8);
        assert!(costs.iter().all(|c| c.is_finite() && *c > 0.0));
    }
}
