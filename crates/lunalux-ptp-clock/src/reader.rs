//! The consuming half: every tool that needs the host's clock.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lunalux_timebase::{
    ClockQuality, ClockState, GrandmasterId, MediaTime, SystemTimeBase, TimeBase,
};

use crate::error::ClockError;
use crate::map::Mapping;
use crate::region::{HeaderProblem, LockState, PublishedClock, VERSION};

/// How long without a heartbeat before the service counts as gone.
///
/// The service beats twenty times a second, so two seconds is a hundred
/// missed beats — comfortably past any scheduling hiccup on a loaded
/// machine, and short enough that a person watching a page sees the
/// truth before they have finished reading the line.
pub const STALE_AFTER: Duration = Duration::from_secs(2);

/// This machine's PTP clock, mapped read-only.
///
/// Open it once and hold it: opening is a syscall, reading is not. The
/// mapping survives the service quitting — the pages outlive the unlink —
/// which is what lets a running sender coast rather than crash when
/// somebody turns PTP off underneath it.
pub struct HostClock {
    map: Mapping,
    path: PathBuf,
    host: SystemTimeBase,
}

impl HostClock {
    /// Opens the machine's clock at the standard path
    /// ([`crate::region_path`]).
    ///
    /// [`ClockError::NotRunning`] — the everyday answer on a machine
    /// nobody has turned PTP on for — is distinguishable from a fault
    /// with [`ClockError::is_off`].
    pub fn open() -> Result<HostClock, ClockError> {
        HostClock::open_at(&crate::region_path())
    }

    /// Opens a clock at an explicit path.
    pub fn open_at(path: &Path) -> Result<HostClock, ClockError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ClockError::NotRunning {
                    path: path.to_path_buf(),
                })
            }
            Err(source) => {
                return Err(ClockError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        let len = file
            .metadata()
            .map_err(|source| ClockError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .len();
        if (len as usize) < crate::region::REGION_LEN {
            // A service that is part-way through creating its region. Not
            // a fault, and not a clock yet either.
            return Err(ClockError::NotRunning {
                path: path.to_path_buf(),
            });
        }
        let map = Mapping::open(file, false).map_err(|source| ClockError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        match map.region().check() {
            Ok(()) => {}
            Err(HeaderProblem::Uninitialised) => {
                return Err(ClockError::NotRunning {
                    path: path.to_path_buf(),
                })
            }
            Err(HeaderProblem::NotOurs) => {
                return Err(ClockError::Malformed {
                    path: path.to_path_buf(),
                    why: "wrong magic",
                })
            }
            Err(HeaderProblem::Length) => {
                return Err(ClockError::Malformed {
                    path: path.to_path_buf(),
                    why: "wrong region length",
                })
            }
            Err(HeaderProblem::Version(found)) => {
                return Err(ClockError::UnsupportedVersion {
                    path: path.to_path_buf(),
                    found,
                    expected: VERSION,
                })
            }
        }
        Ok(HostClock {
            map,
            path: path.to_path_buf(),
            host: SystemTimeBase::new(),
        })
    }

    /// Where this clock lives.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current reading, refusing when the service has gone — the
    /// **slow path**: lock state, offset, and which grandmaster.
    ///
    /// Everything richer than this (frequency trend, path delay, the
    /// grandmaster's priority and class, the cross-domain scan) is the
    /// node service's control channel, not the region (ADR 0030 §6).
    pub fn read(&self) -> Result<PublishedClock, ClockError> {
        let clock = self.coasting()?;
        match self.staleness(&clock) {
            None => Ok(clock),
            Some(age) => Err(ClockError::Stale {
                path: self.path.clone(),
                age,
            }),
        }
    }

    /// The current reading, whether or not the service is still there.
    ///
    /// What the hot path uses: a media clock that stepped the moment a
    /// service went away would be worse than one that coasts, because a
    /// session's RTP timeline is already anchored (PTP-02). Callers that
    /// need to *say* something about the clock use [`HostClock::read`].
    pub fn coasting(&self) -> Result<PublishedClock, ClockError> {
        match self.published() {
            Some(clock) => Ok(clock),
            // The magic is cleared when a service retires cleanly, so a
            // reader holding the mapping notices even though its pages
            // outlive the unlink. An unreadable sequence lock is the
            // other way to get nothing back, and it is a different
            // sentence.
            None if self.map.region().check() == Err(HeaderProblem::Uninitialised) => {
                Err(ClockError::NotRunning {
                    path: self.path.clone(),
                })
            }
            None => Err(ClockError::Corrupt {
                path: self.path.clone(),
            }),
        }
    }

    /// The reading with **no error value built** — what `now()` calls.
    ///
    /// Naming the failure costs a `PathBuf` clone, which is an
    /// allocation, and `now()` is called per packet. In steady state that
    /// branch is never taken, but a sender that outlives its PTP service
    /// would take it for every packet of the rest of its life, and
    /// conventions.md's hot-path rule should not depend on the service
    /// staying up. `None` means "no clock here"; whoever wants to *say*
    /// so calls [`HostClock::coasting`] and gets the sentence.
    fn published(&self) -> Option<PublishedClock> {
        if self.map.region().check() == Err(HeaderProblem::Uninitialised) {
            return None;
        }
        self.map.region().read()
    }

    /// How long the service has been silent, or `None` while it is alive.
    ///
    /// Two ways to be stale, and the second is the interesting one: a
    /// heartbeat *ahead* of the raw clock means the region outlived a
    /// reboot, because the raw clock counts from boot on both platforms.
    fn staleness(&self, clock: &PublishedClock) -> Option<Duration> {
        let now_raw = self.host.raw_clock_ns()?;
        if clock.heartbeat_raw_ns > now_raw {
            return Some(Duration::ZERO);
        }
        let age = Duration::from_nanos(now_raw - clock.heartbeat_raw_ns);
        (age > STALE_AFTER).then_some(age)
    }

    /// Waits for the service's clock to be locked, up to `timeout`.
    ///
    /// On a host where PTP was switched on before the tool started — the
    /// shape ADR 0030 §2 exists to produce — this returns on its first
    /// look and a sender starts instantly. It is still here because a
    /// service that has only just been enabled is legitimately acquiring,
    /// and a tool that raced it would declare `localmac` for no reason.
    pub fn wait_for_lock(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.read().map(|c| c.is_locked()).unwrap_or(false) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A [`TimeBase`] over this clock — the media clock a migrated sender
    /// runs on.
    pub fn timebase(self) -> HostTimeBase {
        HostTimeBase {
            host: SystemTimeBase::new(),
            clock: self,
            holdover: Holdover::new(),
        }
    }
}

/// The grandmaster a reading names, spelled RFC 7273's way.
///
/// `None` when the follower has not selected a master yet — and a clock
/// that cannot name its master must declare `localmac`, never `ptp=`
/// (ADR 0027 §5).
pub fn grandmaster_of(clock: &PublishedClock) -> Option<GrandmasterId> {
    clock.grandmaster.map(|id| GrandmasterId {
        version: "IEEE1588-2008".to_string(),
        identity: GrandmasterId::format_eui64(id),
        domain: Some(clock.domain),
    })
}

/// A [`TimeBase`] whose media time is the **host's** grandmaster time,
/// read out of the shared region.
///
/// This is the consumer half of ADR 0030: the tool runs no follower, owns
/// no PTP port, and pays no acquisition — it maps a page the machine's
/// one service already keeps disciplined.
///
/// # The assumption underneath it
///
/// The anchor in the region is an instant on the **raw host clock**, and
/// this reads that same clock through `lunalux-timebase`
/// (`mach_absolute_time` on macOS, `CLOCK_MONOTONIC_RAW` on Linux). Both
/// are host-wide rather than per-process, which is the entire reason an
/// anchor written by one process means anything in another. There is a
/// cross-process test for it.
pub struct HostTimeBase {
    clock: HostClock,
    host: SystemTimeBase,
    holdover: Holdover,
}

impl HostTimeBase {
    /// The clock underneath, for the slow-path questions.
    pub fn clock(&self) -> &HostClock {
        &self.clock
    }

    /// The reading to work from: the region's if there is one, otherwise
    /// the last one this timebase saw.
    ///
    /// **This is what makes coasting true rather than aspirational.** A
    /// reader whose service goes away still has to answer `now()`, and
    /// the raw host clock is not an answer: it is a different epoch
    /// entirely — grandmaster time on this bench is ~1.1e14 ns against
    /// the host's ~3.0e15, so falling back to it moves the media clock
    /// *backwards by a month*. A session's RTP timeline is already
    /// anchored; what it needs when the discipline stops is the same
    /// affine map, free-running from where it was (PTP-02: a media clock
    /// that steps under a running session is not a media clock).
    fn current(&self) -> Option<PublishedClock> {
        match self.clock.published() {
            Some(clock) => {
                if clock.ever_locked {
                    self.holdover.remember(&clock);
                }
                Some(clock)
            }
            None => self.holdover.recall(),
        }
    }
}

/// The last disciplined reading this timebase saw, kept for after the
/// service goes.
///
/// The region's own sequence lock, on a private page — the problem is the
/// same one (a snapshot read without tearing) and re-deriving the
/// protocol beside the one that already has tests for it would be two
/// places to get it wrong.
///
/// The region's protocol assumes **one** writer, and here every thread
/// calling `now()` is a candidate. `writing` keeps that promise: one
/// thread refreshes and the rest skip it, which costs nothing — they are
/// all trying to store very nearly the same estimate, and the next call
/// picks up what this one skipped.
struct Holdover {
    page: Box<[u8; crate::region::REGION_LEN]>,
    writing: std::sync::atomic::AtomicBool,
    seen: std::sync::atomic::AtomicBool,
}

impl Holdover {
    fn new() -> Holdover {
        Holdover {
            page: Box::new([0u8; crate::region::REGION_LEN]),
            writing: std::sync::atomic::AtomicBool::new(false),
            seen: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn region(&self) -> &crate::region::ClockRegion {
        // SAFETY: the page is owned by this struct, is `REGION_LEN` long
        // and page-sized, and `ClockRegion`'s alignment is asserted at or
        // under eight by a test in `region.rs` — a `Box<[u8; 4096]>` from
        // the global allocator meets that. Nothing else aliases it.
        unsafe { &*(self.page.as_ptr() as *const crate::region::ClockRegion) }
    }

    fn remember(&self, clock: &PublishedClock) {
        use std::sync::atomic::Ordering;
        if self.writing.swap(true, Ordering::Acquire) {
            return;
        }
        self.region().publish(clock);
        self.seen.store(true, Ordering::Release);
        self.writing.store(false, Ordering::Release);
    }

    fn recall(&self) -> Option<PublishedClock> {
        use std::sync::atomic::Ordering;
        if !self.seen.load(Ordering::Acquire) {
            return None;
        }
        self.region().read()
    }
}

impl TimeBase for HostTimeBase {
    /// Two clock reads and a handful of relaxed loads: no allocation, no
    /// lock, no syscall (`conventions.md`'s hot-path rules, and this is
    /// called per packet).
    fn now(&self) -> MediaTime {
        let raw = self.host.raw_clock_ns().unwrap_or(0);
        // No error value is built on this path, in any branch: naming a
        // refusal costs a `PathBuf` clone, and this runs per packet.
        match self.current() {
            Some(clock) if clock.ever_locked => MediaTime(clock.estimate(raw)),
            // Before the first lock there is no grandmaster time to
            // report and none to invent. The raw host clock is monotonic
            // and honest, and `quality()` says FreeRunning so nothing
            // downstream mistakes it for PTP. *After* a first lock this
            // arm is unreachable — `current()` keeps the estimate.
            _ => MediaTime(raw.min(i64::MAX as u64) as i64),
        }
    }

    fn quality(&self) -> ClockQuality {
        let gone = self.clock.published().is_none();
        let Some(clock) = self.current() else {
            return ClockQuality::free_running("host-ptp (service not running)");
        };
        // A service that has gone is holdover however fresh its last
        // heartbeat was: there is nobody disciplining this clock any
        // more, and that is exactly what holdover means.
        let stale = if gone {
            Some(Duration::ZERO)
        } else {
            self.clock.staleness(&clock)
        };
        let state = match (clock.state, clock.ever_locked, stale.is_some()) {
            // A clock nobody is disciplining any more is coasting, which
            // is exactly what holdover means.
            (_, true, true) => ClockState::Holdover,
            (LockState::Locked, true, false) => ClockState::Locked,
            (_, true, false) => ClockState::Holdover,
            (_, false, _) => ClockState::FreeRunning,
        };
        let gm = grandmaster_of(&clock);
        let source = match (&gm, stale) {
            (_, Some(_)) if gone => "host-ptp (service stopped, coasting)".to_string(),
            (_, Some(_)) => "host-ptp (service silent)".to_string(),
            (Some(gm), None) => format!(
                "host-ptp gm={} domain={}",
                gm.identity,
                gm.domain.unwrap_or(0)
            ),
            (None, None) => "host-ptp (no master)".to_string(),
        };
        ClockQuality {
            state,
            est_error: clock
                .ever_locked
                .then(|| Duration::from_nanos(clock.error_ns)),
            source,
            // Only a clock that is actually disciplined names its
            // grandmaster — a free-running backend that named one would
            // be inviting a `ts-refclk:ptp=` it has not earned.
            grandmaster: match state {
                ClockState::Locked | ClockState::Holdover => gm,
                ClockState::FreeRunning => None,
            },
        }
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        self.host.raw_clock_ns()
    }

    /// Passed straight through: ADR 0014's wallclock is RTCP/NMOS-only
    /// and stays `CLOCK_REALTIME`. PTP disciplines the *media* clock here
    /// and nothing else.
    fn wallclock_ns(&self) -> Option<u64> {
        self.host.wallclock_ns()
    }
}
