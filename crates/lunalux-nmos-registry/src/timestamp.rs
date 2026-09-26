//! TAI timestamps, which are how IS-04 orders everything.
//!
//! Two different things in this crate are timestamps and they must not be
//! confused:
//!
//! - A resource's **`version`**, written by whoever registered it. The
//!   registry never interprets it beyond checking its spelling — it is the
//!   node's statement about its own resource.
//! - A resource's **update time**, written by *this* registry when it
//!   accepted the registration. Query paging is defined entirely in terms
//!   of these, and a client pages through the registry by handing them
//!   back as `paging.since` / `paging.until`.
//!
//! # Why this is not `lunalux_nmos_node::ResourceVersion`
//!
//! That type exists, spells the same `<seconds>:<nanoseconds>` and uses the
//! same leap-second constant. Depending on it would make this crate need
//! our *node* crate, and ADR 0021's whole point is that our registry and
//! our node are decoupled by the standard — a registry that links the node
//! is a matched pair waiting to happen, even if only at the Cargo level.
//! The overlap is thirty lines of arithmetic against a wire format neither
//! of us owns, which is the cheaper of the two prices.

use std::fmt;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds TAI runs ahead of UTC.
///
/// 37 since 2017-01-01, with none scheduled before 2035. The AMWA test
/// suite computes its own expectations the same way and compares them with
/// ours, so an offset that disagreed with the world's would show up as
/// "API and Testing Tool clocks appear not to be synchronized" rather than
/// as anything subtle.
const TAI_MINUS_UTC_SECONDS: u64 = 37;

/// A moment, as IS-04 writes one: `<seconds>:<nanoseconds>` in TAI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Timestamp {
    seconds: u64,
    nanoseconds: u32,
}

impl Timestamp {
    /// `0:0` — before everything. This is what the Query API reports as
    /// `X-Paging-Since` when a client asked for no lower bound, and what
    /// the `first` page link points at.
    pub const EPOCH: Timestamp = Timestamp {
        seconds: 0,
        nanoseconds: 0,
    };

    /// This moment, in TAI.
    pub fn now() -> Timestamp {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Timestamp {
            seconds: now.as_secs() + TAI_MINUS_UTC_SECONDS,
            nanoseconds: now.subsec_nanos(),
        }
    }

    /// Reads the `<seconds>:<nanoseconds>` spelling, strictly.
    ///
    /// `None` for anything else. These arrive as query parameters from
    /// controllers we did not write, so a leading `+`, a float, or a
    /// nanosecond field that is not one is a 400 and not a panic.
    pub fn parse(text: &str) -> Option<Timestamp> {
        let (seconds, nanoseconds) = text.split_once(':')?;
        if seconds.is_empty() || nanoseconds.is_empty() {
            return None;
        }
        if !seconds.bytes().all(|b| b.is_ascii_digit())
            || !nanoseconds.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let nanoseconds: u32 = nanoseconds.parse().ok()?;
        (nanoseconds < 1_000_000_000).then_some(Timestamp {
            seconds: seconds.parse().ok()?,
            nanoseconds,
        })
    }

    /// The whole seconds part — what node health is reported in, IS-04
    /// health being a count of seconds rather than a full timestamp.
    pub fn seconds(self) -> u64 {
        self.seconds
    }

    /// Nanoseconds from `earlier` to this moment, zero if `earlier` is not
    /// earlier.
    ///
    /// What expiry is judged in. Whole seconds are right for *reporting*
    /// health and wrong for *judging* it: a node heard at 5.999 s and
    /// judged at 6.001 s would read one second old after two milliseconds.
    pub(crate) fn nanos_since(self, earlier: Timestamp) -> u128 {
        let at = |t: Timestamp| u128::from(t.seconds) * 1_000_000_000 + u128::from(t.nanoseconds);
        at(self).saturating_sub(at(earlier))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.seconds, self.nanoseconds)
    }
}

/// Hands out strictly increasing update times.
///
/// "Strictly" is load-bearing rather than tidy. Paging cursors are update
/// times, and the window a client asks for is *exclusive* at the `since`
/// end — so two resources sharing an update time is a resource a client
/// can never page past, and the pair would be split at every boundary. A
/// system clock coarser than the loop that registers a sender, its flow
/// and its source in one go would produce exactly that.
#[derive(Debug)]
pub struct UpdateClock {
    last: Mutex<Timestamp>,
}

impl UpdateClock {
    /// A clock that has handed out nothing yet.
    pub fn new() -> UpdateClock {
        UpdateClock {
            last: Mutex::new(Timestamp::EPOCH),
        }
    }

    /// The next update time: now, or one nanosecond past the last one if
    /// now is not later than it.
    pub fn stamp(&self) -> Timestamp {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Timestamp::now();
        let next = if now > *last {
            now
        } else {
            let mut next = *last;
            next.nanoseconds += 1;
            if next.nanoseconds == 1_000_000_000 {
                next.nanoseconds = 0;
                next.seconds += 1;
            }
            next
        };
        *last = next;
        next
    }
}

impl Default for UpdateClock {
    fn default() -> Self {
        UpdateClock::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spelling_is_seconds_colon_nanoseconds() {
        let parsed = Timestamp::parse("1539092520:12286989").expect("a well-formed timestamp");
        assert_eq!(parsed.to_string(), "1539092520:12286989");
        assert_eq!(Timestamp::EPOCH.to_string(), "0:0");
        assert_eq!(Timestamp::parse("0:0"), Some(Timestamp::EPOCH));
    }

    /// Paging cursors come off the wire from controllers we did not write.
    #[test]
    fn anything_that_is_not_that_spelling_is_refused_rather_than_guessed_at() {
        for bad in [
            "",
            "1539092520",
            "1539092520:",
            ":12286989",
            "-1:0",
            "+1:0",
            "1.5:0",
            "1:1000000000",
            "1:2:3",
            "now",
        ] {
            assert_eq!(Timestamp::parse(bad), None, "{bad} was accepted");
        }
    }

    #[test]
    fn timestamps_order_by_seconds_then_nanoseconds() {
        let a = Timestamp::parse("100:5").unwrap();
        let b = Timestamp::parse("100:6").unwrap();
        let c = Timestamp::parse("101:0").unwrap();
        assert!(a < b && b < c);
        assert!(Timestamp::EPOCH < a);
    }

    /// The property paging depends on: no two resources can share an
    /// update time, however fast they are registered.
    #[test]
    fn the_update_clock_never_repeats_itself() {
        let clock = UpdateClock::new();
        let mut previous = clock.stamp();
        for _ in 0..10_000 {
            let next = clock.stamp();
            assert!(next > previous, "{next} did not follow {previous}");
            previous = next;
        }
    }

    #[test]
    fn update_times_are_tai_and_therefore_ahead_of_this_machines_clock() {
        let utc = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(Timestamp::now().seconds(), utc + TAI_MINUS_UTC_SECONDS);
    }
}
