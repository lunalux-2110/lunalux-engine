//! Thread scheduling priority, and what macOS actually lets an unprivileged
//! process have.
//!
//! macOS APIs consulted:
//!
//! - `pthread_set_qos_class_self_np(3)` / `pthread_get_qos_class_np(3)`:
//!   the documented, entitlement-free way to raise a thread's scheduling
//!   class. `QOS_CLASS_USER_INTERACTIVE` is the highest a process may
//!   request for itself.
//! - `thread_policy_set(2)` with `THREAD_TIME_CONSTRAINT_POLICY`
//!   (`<mach/thread_policy.h>`): Mach's real-time band — the mechanism
//!   CoreAudio's render threads use. `period`, `computation` and
//!   `constraint` are in `mach_absolute_time` units; `preemptible = 0` asks
//!   for a non-preemptible slice.
//!
//! Neither call needs root, but "the call returned success" and "the thread
//! is actually in that band" are different claims, so everything applied
//! here is read back and reported. The brief asks what is *actually*
//! settable without root; this module answers by trying and looking.

use std::fmt;

use super::clock::MachTimebase;
use super::ffi;
use crate::json::Json;

/// Scheduling treatment to request for a measurement thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityKind {
    /// Whatever a plain `std::thread::spawn` gets. The baseline every other
    /// row is compared against.
    Default,
    /// `QOS_CLASS_USER_INTERACTIVE` via `pthread_set_qos_class_self_np`.
    QosUserInteractive,
    /// Mach `THREAD_TIME_CONSTRAINT_POLICY`, sized from the pacing interval
    /// the thread is about to attempt.
    TimeConstraint,
}

impl PriorityKind {
    pub fn name(self) -> &'static str {
        match self {
            PriorityKind::Default => "default",
            PriorityKind::QosUserInteractive => "qos-user-interactive",
            PriorityKind::TimeConstraint => "time-constraint",
        }
    }
}

impl fmt::Display for PriorityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What happened when a [`PriorityKind`] was applied, including the
/// read-back — a request that "succeeded" but did not stick is a finding,
/// not a footnote.
#[derive(Debug, Clone)]
pub struct PriorityOutcome {
    pub requested: PriorityKind,
    /// The set call reported success.
    pub applied: bool,
    /// Exact call and result, e.g. `pthread_set_qos_class_self_np: ok`.
    pub detail: String,
    /// QoS class the thread reports afterwards.
    pub qos_readback: String,
    /// Time-constraint parameters actually in force, if any.
    pub time_constraint_readback: Option<TimeConstraint>,
}

impl PriorityOutcome {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("requested", Json::str(self.requested.name())),
            ("applied", Json::Bool(self.applied)),
            ("detail", Json::str(&self.detail)),
            ("qos_readback", Json::str(&self.qos_readback)),
            (
                "time_constraint_readback",
                match &self.time_constraint_readback {
                    Some(tc) => tc.to_json(),
                    None => Json::Null,
                },
            ),
        ])
    }
}

/// A `thread_time_constraint_policy`, in nanoseconds rather than the mach
/// ticks the kernel speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeConstraint {
    pub period_ns: u64,
    pub computation_ns: u64,
    pub constraint_ns: u64,
    pub preemptible: bool,
}

impl TimeConstraint {
    /// Sizes a real-time reservation for a thread that wants to wake every
    /// `interval_ns` and do a little work each time.
    ///
    /// `computation` is half the period and `constraint` the whole period:
    /// a sender needs its slice *before* the next packet is due, and asking
    /// for more computation than that is how the kernel is told to refuse.
    /// The kernel clamps these; the read-back is what matters.
    ///
    /// This rule ties `period` and `computation` together, which is why
    /// TR-01 could only observe their *joint* floor; TR-02 varies them
    /// independently by constructing the struct directly.
    pub fn for_interval(interval_ns: u64) -> TimeConstraint {
        TimeConstraint {
            period_ns: interval_ns,
            computation_ns: (interval_ns / 2).max(1),
            constraint_ns: interval_ns,
            preemptible: false,
        }
    }

    /// The exact `u32` tick values this reservation becomes on the way to
    /// the kernel.
    pub fn to_ticks(self) -> PolicyTicks {
        let tb = MachTimebase::get();
        PolicyTicks {
            period: clamp_u32(tb.ns_to_ticks(self.period_ns)),
            computation: clamp_u32(tb.ns_to_ticks(self.computation_ns)),
            constraint: clamp_u32(tb.ns_to_ticks(self.constraint_ns)),
            preemptible: self.preemptible,
        }
    }

    pub fn to_json(self) -> Json {
        Json::obj([
            ("period_ns", Json::Int(self.period_ns as i64)),
            ("computation_ns", Json::Int(self.computation_ns as i64)),
            ("constraint_ns", Json::Int(self.constraint_ns as i64)),
            ("preemptible", Json::Bool(self.preemptible)),
        ])
    }
}

/// A reservation in the kernel's own unit.
///
/// Recorded alongside the nanosecond form because the tick values are what
/// `thread_policy_set` actually judged, and because a granted-then-clamped
/// reservation is only visible by comparing ticks: the ns round trip hides
/// differences smaller than one 41.7 ns tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyTicks {
    pub period: u32,
    pub computation: u32,
    pub constraint: u32,
    pub preemptible: bool,
}

impl PolicyTicks {
    /// The same reservation in nanoseconds.
    pub fn to_ns(self) -> TimeConstraint {
        let tb = MachTimebase::get();
        TimeConstraint {
            period_ns: tb.ticks_to_ns(self.period as u64),
            computation_ns: tb.ticks_to_ns(self.computation as u64),
            constraint_ns: tb.ticks_to_ns(self.constraint as u64),
            preemptible: self.preemptible,
        }
    }

    pub fn to_json(self) -> Json {
        Json::obj([
            ("period", Json::Int(self.period as i64)),
            ("computation", Json::Int(self.computation as i64)),
            ("constraint", Json::Int(self.constraint as i64)),
            ("preemptible", Json::Bool(self.preemptible)),
        ])
    }
}

/// One `thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY)` attempt: what was
/// asked for, in both units, what the kernel returned, and what it says is
/// in force afterwards.
///
/// All three are recorded because they can disagree. A rejected request
/// must leave no reservation behind (`readback == None`), and a granted one
/// may have been clamped to something other than what was asked — neither
/// is visible from the return code alone.
#[derive(Debug, Clone)]
pub struct ConstraintAttempt {
    pub requested: TimeConstraint,
    pub requested_ticks: PolicyTicks,
    pub granted: bool,
    pub kern_return: libc::kern_return_t,
    /// `mach_error_string`'s text for [`ConstraintAttempt::kern_return`], so
    /// the tool never guesses at Mach error numbers.
    pub kern_return_text: String,
    pub readback: Option<PolicyTicks>,
}

impl ConstraintAttempt {
    /// True when the kernel granted the reservation but put something other
    /// than the requested numbers in force.
    pub fn clamped(&self) -> bool {
        match self.readback {
            Some(actual) => actual != self.requested_ticks,
            None => false,
        }
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            ("requested", self.requested.to_json()),
            ("requested_ticks", self.requested_ticks.to_json()),
            ("granted", Json::Bool(self.granted)),
            ("kern_return", Json::Int(self.kern_return as i64)),
            ("kern_return_text", Json::str(&self.kern_return_text)),
            (
                "readback_ticks",
                match self.readback {
                    Some(t) => t.to_json(),
                    None => Json::Null,
                },
            ),
            (
                "readback_ns",
                match self.readback {
                    Some(t) => t.to_ns().to_json(),
                    None => Json::Null,
                },
            ),
            ("clamped", Json::Bool(self.clamped())),
        ])
    }
}

/// Asks the kernel for `tc` on the *calling* thread and reports everything
/// it said.
///
/// The reservation is not undone afterwards, because it cannot reliably be:
/// callers give each attempt its own short-lived thread.
pub fn try_time_constraint(tc: TimeConstraint) -> ConstraintAttempt {
    let requested_ticks = tc.to_ticks();
    let rc = set_policy(requested_ticks);
    ConstraintAttempt {
        requested: tc,
        requested_ticks,
        granted: rc == 0,
        kern_return: rc,
        kern_return_text: ffi::kern_return_str(rc),
        readback: read_time_constraint_ticks(),
    }
}

/// Applies `kind` to the *calling* thread and reports what stuck.
///
/// `interval_ns` sizes the time-constraint reservation and is ignored by
/// the other kinds.
pub fn apply(kind: PriorityKind, interval_ns: u64) -> PriorityOutcome {
    let (applied, detail) = match kind {
        PriorityKind::Default => (true, "left at thread default".to_string()),
        PriorityKind::QosUserInteractive => set_qos(ffi::QOS_CLASS_USER_INTERACTIVE),
        PriorityKind::TimeConstraint => {
            set_time_constraint(TimeConstraint::for_interval(interval_ns))
        }
    };
    PriorityOutcome {
        requested: kind,
        applied,
        detail,
        qos_readback: read_qos(),
        time_constraint_readback: read_time_constraint(),
    }
}

fn set_qos(class: ffi::qos_class_t) -> (bool, String) {
    // SAFETY: both arguments are scalars; the call only affects the calling
    // thread's own scheduling attributes.
    let rc = unsafe { ffi::pthread_set_qos_class_self_np(class, 0) };
    if rc == 0 {
        (
            true,
            format!(
                "pthread_set_qos_class_self_np({}): ok",
                ffi::qos_class_name(class)
            ),
        )
    } else {
        (
            false,
            format!(
                "pthread_set_qos_class_self_np({}): {}",
                ffi::qos_class_name(class),
                std::io::Error::from_raw_os_error(rc)
            ),
        )
    }
}

fn set_time_constraint(tc: TimeConstraint) -> (bool, String) {
    let attempt = try_time_constraint(tc);
    let t = attempt.requested_ticks;
    let requested = format!(
        "period={} computation={} constraint={} ticks",
        t.period, t.computation, t.constraint
    );
    if attempt.granted {
        (
            true,
            format!("thread_policy_set(TIME_CONSTRAINT, {requested}): ok"),
        )
    } else {
        (
            false,
            format!(
                "thread_policy_set(TIME_CONSTRAINT, {requested}): {}",
                attempt.kern_return_text
            ),
        )
    }
}

/// The `thread_policy_set` call itself; returns the raw `kern_return_t`.
fn set_policy(ticks: PolicyTicks) -> libc::kern_return_t {
    let mut policy = libc::thread_time_constraint_policy {
        period: ticks.period,
        computation: ticks.computation,
        constraint: ticks.constraint,
        preemptible: if ticks.preemptible { 1 } else { 0 },
    };
    // SAFETY: `mach_thread_self` returns a send right to the calling
    // thread's port. `thread_policy_set` reads `count` `integer_t`s through
    // the pointer; `THREAD_TIME_CONSTRAINT_POLICY_COUNT` is exactly the
    // four 32-bit fields of the struct we pass, so it cannot read past it.
    // The port right is deallocated below, as `mach_thread_self` requires.
    let (rc, port) = unsafe {
        let port = ffi::mach_thread_self();
        let rc = libc::thread_policy_set(
            port,
            ffi::THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy as *mut _ as libc::thread_policy_t,
            ffi::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        (rc, port)
    };
    // SAFETY: `port` is the send right `mach_thread_self` just handed us and
    // has not been released; leaking it would exhaust the port table over a
    // long run.
    unsafe { ffi::mach_port_deallocate(ffi::mach_task_self(), port) };
    rc
}

/// The QoS class the calling thread reports right now.
fn read_qos() -> String {
    let mut class: ffi::qos_class_t = 0;
    let mut relative: libc::c_int = 0;
    // SAFETY: both out-pointers are to live locals of the right type;
    // `pthread_self` is always valid for the calling thread.
    let rc =
        unsafe { ffi::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative) };
    if rc != 0 {
        return format!("unavailable ({})", std::io::Error::from_raw_os_error(rc));
    }
    if relative == 0 {
        ffi::qos_class_name(class).to_string()
    } else {
        format!("{}{relative}", ffi::qos_class_name(class))
    }
}

/// The time-constraint policy actually in force on the calling thread, or
/// `None` when the kernel reports it is using the default (i.e. the thread
/// is not real-time).
fn read_time_constraint() -> Option<TimeConstraint> {
    read_time_constraint_ticks().map(PolicyTicks::to_ns)
}

/// As [`read_time_constraint`], in the kernel's own unit.
fn read_time_constraint_ticks() -> Option<PolicyTicks> {
    let mut policy = libc::thread_time_constraint_policy {
        period: 0,
        computation: 0,
        constraint: 0,
        preemptible: 0,
    };
    let mut count = ffi::THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    let mut get_default: libc::boolean_t = 0;
    // SAFETY: mirrors `set_time_constraint` — `count` describes the same
    // four-field struct, and both out-pointers are live locals. The port
    // right is deallocated immediately after.
    let (rc, port) = unsafe {
        let port = ffi::mach_thread_self();
        let rc = libc::thread_policy_get(
            port,
            ffi::THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy as *mut _ as libc::thread_policy_t,
            &mut count,
            &mut get_default,
        );
        (rc, port)
    };
    // SAFETY: as above — release the right we just acquired.
    unsafe { ffi::mach_port_deallocate(ffi::mach_task_self(), port) };

    if rc != 0 || get_default != 0 {
        return None;
    }
    Some(PolicyTicks {
        period: policy.period,
        computation: policy.computation,
        constraint: policy.constraint,
        preemptible: policy.preemptible != 0,
    })
}

/// The policy fields are `u32`; saturate rather than wrap, so an absurd
/// interval produces a rejected request instead of a tiny accepted one.
fn clamp_u32(v: u64) -> u32 {
    v.min(u32::MAX as u64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_priority_always_applies() {
        let out = apply(PriorityKind::Default, 1_000_000);
        assert!(out.applied);
    }

    #[test]
    fn time_constraint_sizing_is_proportional() {
        let tc = TimeConstraint::for_interval(1_000_000);
        assert_eq!(tc.period_ns, 1_000_000);
        assert_eq!(tc.computation_ns, 500_000);
        assert_eq!(tc.constraint_ns, 1_000_000);
        assert!(!tc.preemptible);
        // Never zero, even for an interval below the tick.
        assert_eq!(TimeConstraint::for_interval(1).computation_ns, 1);
    }

    #[test]
    fn clamping_saturates_instead_of_wrapping() {
        assert_eq!(clamp_u32(u64::MAX), u32::MAX);
        assert_eq!(clamp_u32(7), 7);
    }

    #[test]
    fn tick_conversion_round_trips_within_a_tick() {
        let tc = TimeConstraint {
            period_ns: 1_000_000,
            computation_ns: 50_000,
            constraint_ns: 250_000,
            preemptible: true,
        };
        let back = tc.to_ticks().to_ns();
        let tick = MachTimebase::get().tick_ns().ceil() as i64;
        for (a, b) in [
            (tc.period_ns, back.period_ns),
            (tc.computation_ns, back.computation_ns),
            (tc.constraint_ns, back.constraint_ns),
        ] {
            assert!((a as i64 - b as i64).abs() <= tick, "{a} vs {b}");
        }
        assert!(back.preemptible);
    }

    #[test]
    fn a_grantable_reservation_reads_back_unclamped() {
        // 1 ms with TR-01's sizing is the reservation TR-01 measured as
        // granted; if this ever fails the whole burst-pacing result moved.
        let attempt =
            std::thread::spawn(|| try_time_constraint(TimeConstraint::for_interval(1_000_000)))
                .join()
                .unwrap();
        assert!(attempt.granted, "{}", attempt.kern_return_text);
        let in_force = attempt.readback.expect("a granted reservation is in force");
        assert_eq!(in_force, attempt.requested_ticks);
        assert!(!attempt.clamped());
    }

    #[test]
    fn an_attempt_records_a_self_consistent_verdict() {
        // `constraint` below `computation` is the one combination that is
        // nonsense by construction. Whichever way the kernel rules on it,
        // the record must agree with itself: a rejection leaves no
        // reservation in force, a grant leaves one.
        let attempt = std::thread::spawn(|| {
            try_time_constraint(TimeConstraint {
                period_ns: 1_000_000,
                computation_ns: 1_000_000,
                constraint_ns: 1_000,
                preemptible: false,
            })
        })
        .join()
        .unwrap();
        assert_eq!(attempt.granted, attempt.kern_return == 0);
        assert_eq!(attempt.granted, attempt.readback.is_some());
    }

    #[test]
    fn qos_can_be_raised_on_a_worker_thread() {
        // Runs on its own thread: raising the test harness's QoS would leak
        // into every other test in this binary.
        let out = std::thread::spawn(|| apply(PriorityKind::QosUserInteractive, 1_000_000))
            .join()
            .unwrap();
        assert!(out.applied, "{}", out.detail);
        assert_eq!(out.qos_readback, "user-interactive");
    }
}
