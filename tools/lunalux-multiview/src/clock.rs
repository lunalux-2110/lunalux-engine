//! The clock the wall's outputs run on: this machine's PTP clock when it
//! has one, free-running when it does not (MV-10's "PTP follows Bench").
//!
//! PTP is a machine service (ADR 0030): the node service LunaLux Bench
//! hosts keeps the one follower and publishes its clock in shared memory,
//! and every sender on the machine reads that. So a wall has no PTP
//! setting of its own — switching PTP on in LunaLux's Settings is what
//! puts the wall's outputs on the house clock, and the SDP says which
//! clock they are on because the engine reads it off the timebase
//! (`ts-refclk:ptp=…` or `localmac=…`).
//!
//! Unlike `lunalux-pattern --ptp`, a wall does not refuse to start without
//! PTP: nobody asked it for PTP, the machine either has it or not, and a
//! wall that will not open because the house clock is off is a TV that
//! will not turn on. It says which clock it took, once, and on its page.

use std::sync::Arc;
use std::time::Duration;

use lunalux_ptp_clock::HostClock;
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// How long an output waits for a clock that is there but still locking,
/// before it starts free-running. Normally zero: the service holds the
/// lock long before a wall starts (ADR 0030 §2). It matters only when PTP
/// was switched on a moment ago.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// A clock for one output, and a sentence about which clock it is.
pub fn timebase() -> (Arc<dyn TimeBase>, String) {
    match HostClock::open() {
        Ok(clock) => match clock.read() {
            Ok(_) => {
                let locked = clock.wait_for_lock(LOCK_WAIT);
                let said = match clock.read() {
                    Ok(published) if locked => {
                        match lunalux_ptp_clock::grandmaster_of(&published) {
                            Some(gm) => format!(
                                "on this machine's PTP clock, locked to {} domain {}",
                                gm.identity,
                                gm.domain.unwrap_or(0)
                            ),
                            None => "on this machine's PTP clock, locked".to_string(),
                        }
                    }
                    _ => "on this machine's PTP clock, which is not locked yet — the SDP says \
                          localmac until it is restarted locked"
                        .to_string(),
                };
                (Arc::new(clock.timebase()), said)
            }
            Err(e) => free_running(&format!("the PTP clock is not being kept ({e})")),
        },
        Err(e) if e.is_off() => free_running("PTP is off in LunaLux's Settings"),
        Err(e) => free_running(&format!("the PTP clock could not be read ({e})")),
    }
}

fn free_running(why: &str) -> (Arc<dyn TimeBase>, String) {
    (
        Arc::new(SystemTimeBase::new()),
        format!("free-running: {why}"),
    )
}

/// Which clock an output started now would run on, in a sentence — for the
/// wall's page, without waiting for a lock.
pub fn describe() -> String {
    match HostClock::open() {
        Ok(clock) => match clock.read() {
            Ok(published) => match lunalux_ptp_clock::grandmaster_of(&published) {
                Some(gm) if published.state == lunalux_ptp_clock::LockState::Locked => format!(
                    "PTP: locked to {} domain {} — the outputs follow it.",
                    gm.identity,
                    gm.domain.unwrap_or(0)
                ),
                _ => "PTP: on, not locked yet.".to_string(),
            },
            Err(_) => "PTP: the clock is not being kept — the outputs free-run.".to_string(),
        },
        Err(e) if e.is_off() => {
            "PTP: off in LunaLux's Settings — the outputs free-run.".to_string()
        }
        Err(e) => format!("PTP: could not be read ({e}) — the outputs free-run."),
    }
}
