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
    pub fn for_interval(interval_ns: u64) -> TimeConstraint {
        TimeConstraint {
            period_ns: interval_ns,
            computation_ns: (interval_ns / 2).max(1),
            constraint_ns: interval_ns,
            preemptible: false,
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
    let tb = MachTimebase::get();
    let mut policy = libc::thread_time_constraint_policy {
        period: clamp_u32(tb.ns_to_ticks(tc.period_ns)),
        computation: clamp_u32(tb.ns_to_ticks(tc.computation_ns)),
        constraint: clamp_u32(tb.ns_to_ticks(tc.constraint_ns)),
        preemptible: if tc.preemptible { 1 } else { 0 },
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

    let requested = format!(
        "period={} computation={} constraint={} ticks",
        policy.period, policy.computation, policy.constraint
    );
    if rc == 0 {
        (
            true,
            format!("thread_policy_set(TIME_CONSTRAINT, {requested}): ok"),
        )
    } else {
        (
            false,
            format!(
                "thread_policy_set(TIME_CONSTRAINT, {requested}): {}",
                ffi::kern_return_str(rc)
            ),
        )
    }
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
    let tb = MachTimebase::get();
    Some(TimeConstraint {
        period_ns: tb.ticks_to_ns(policy.period as u64),
        computation_ns: tb.ticks_to_ns(policy.computation as u64),
        constraint_ns: tb.ticks_to_ns(policy.constraint as u64),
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
