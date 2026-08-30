//! When a resource last changed, and how a watcher finds out cheaply.
//!
//! Two related things IS-04 asks for, kept together because one drives the
//! other:
//!
//! - Every resource carries a **`version`**: a TAI timestamp written
//!   `<seconds>:<nanoseconds>`, restamped whenever any of its attributes
//!   change.
//! - The node's mDNS advertisement carries **`ver_*` TXT counters**, one
//!   per resource type, each bumped when that type's list changes. A
//!   controller watching the TXT record therefore learns *that* something
//!   changed without polling the Node API at all — which is the mechanism
//!   M6-03 found on the bench converter and the reason a bench with several
//!   nodes on it stays cheap to watch.
//!
//! Advertising them is M6-03's job. This crate's job is to have them right
//! and expose them ([`crate::Node::counters`]).

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds TAI runs ahead of UTC.
///
/// 37 since 2017-01-01, and unchanged since: no leap second has been
/// scheduled between then and this crate being written, and the IERS has
/// signalled that none is expected before 2035. A wrong offset here does
/// not break anything structurally — versions stay ordered and comparable,
/// they are simply offset — so a constant with this note is the honest
/// trade against dragging a leap-second table into a control-plane crate.
/// Revisit if one is ever announced.
const TAI_MINUS_UTC_SECONDS: u64 = 37;

/// A resource's `version`: the TAI moment it last changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResourceVersion {
    seconds: u64,
    nanoseconds: u32,
}

impl ResourceVersion {
    /// This moment, in TAI.
    ///
    /// Unlike [`VersionClock::stamp`] this makes no promise of being
    /// distinct from the last one handed out — it is used for IS-05
    /// activation times, where the honest answer is "when it happened" and
    /// two activations in the same nanosecond are not a problem anyone has.
    pub fn now() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            seconds: now.as_secs() + TAI_MINUS_UTC_SECONDS,
            nanoseconds: now.subsec_nanos(),
        }
    }

    /// Reads the `<seconds>:<nanoseconds>` spelling IS-04 and IS-05 both
    /// use. `None` for anything else — a controller's scheduled activation
    /// time arrives as text off the wire and is not to be trusted.
    pub fn parse(text: &str) -> Option<Self> {
        let (seconds, nanoseconds) = text.split_once(':')?;
        let nanoseconds: u32 = nanoseconds.parse().ok()?;
        (nanoseconds < 1_000_000_000).then_some(Self {
            seconds: seconds.parse().ok()?,
            nanoseconds,
        })
    }

    /// This moment plus `offset`, for a relative scheduled activation.
    pub fn plus(self, offset: ResourceVersion) -> Self {
        let nanoseconds = self.nanoseconds as u64 + offset.nanoseconds as u64;
        Self {
            seconds: self.seconds + offset.seconds + nanoseconds / 1_000_000_000,
            nanoseconds: (nanoseconds % 1_000_000_000) as u32,
        }
    }
}

impl fmt::Display for ResourceVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.seconds, self.nanoseconds)
    }
}

/// Hands out strictly increasing [`ResourceVersion`]s.
///
/// "Strictly" is the part that matters. Registering a sender restamps the
/// sender, its flow, its source and the device in one go, and a system
/// clock whose resolution is coarser than that loop is fast would otherwise
/// give two of them the same version — which a registry reads as "did not
/// change". Nudging by a nanosecond keeps the order true; the values stay
/// within a hair of the real time either way.
#[derive(Debug, Clone, Copy)]
pub struct VersionClock {
    last: ResourceVersion,
}

impl VersionClock {
    pub fn new() -> Self {
        Self {
            last: ResourceVersion {
                seconds: 0,
                nanoseconds: 0,
            },
        }
    }

    /// The next version stamp: now, or one nanosecond after the last one
    /// handed out, whichever is later.
    pub fn stamp(&mut self) -> ResourceVersion {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut next = ResourceVersion {
            seconds: now.as_secs() + TAI_MINUS_UTC_SECONDS,
            nanoseconds: now.subsec_nanos(),
        };
        if next <= self.last {
            next = ResourceVersion {
                seconds: self.last.seconds + u64::from(self.last.nanoseconds == 999_999_999),
                nanoseconds: if self.last.nanoseconds == 999_999_999 {
                    0
                } else {
                    self.last.nanoseconds + 1
                },
            };
        }
        self.last = next;
        next
    }
}

impl Default for VersionClock {
    fn default() -> Self {
        Self::new()
    }
}

/// The `ver_*` change counters, one per IS-04 resource type.
///
/// Eight-bit and wrapping, because that is what they are on the wire: an
/// mDNS TXT value a controller compares against the last one it saw. A
/// watcher that misses 256 changes in a row is a watcher that was not
/// watching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// `ver_slf` — the node's own resource.
    pub node: u8,
    /// `ver_dvc` — the device list.
    pub device: u8,
    /// `ver_src` — the source list.
    pub source: u8,
    /// `ver_flw` — the flow list.
    pub flow: u8,
    /// `ver_snd` — the sender list.
    pub sender: u8,
    /// `ver_rcv` — the receiver list.
    pub receiver: u8,
}

impl Counters {
    /// The TXT record keys and values an advertiser (M6-03) publishes,
    /// spelled the way IS-04 spells them.
    pub fn txt_records(&self) -> [(&'static str, u8); 6] {
        [
            ("ver_slf", self.node),
            ("ver_dvc", self.device),
            ("ver_src", self.source),
            ("ver_flw", self.flow),
            ("ver_snd", self.sender),
            ("ver_rcv", self.receiver),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_written_the_way_is04_reads_them() {
        let version = ResourceVersion {
            seconds: 1_724_900_000,
            nanoseconds: 12_345,
        };
        assert_eq!(version.to_string(), "1724900000:12345");
    }

    #[test]
    fn every_stamp_is_strictly_later_than_the_one_before() {
        let mut clock = VersionClock::new();
        let mut previous = clock.stamp();
        for _ in 0..10_000 {
            let next = clock.stamp();
            assert!(next > previous, "{next} did not follow {previous}");
            previous = next;
        }
    }

    #[test]
    fn a_stamp_at_the_end_of_a_second_carries_into_the_next_one() {
        let mut clock = VersionClock {
            // Far enough in the future that the real clock cannot overtake
            // it, so the carry path is the one under test.
            last: ResourceVersion {
                seconds: u64::MAX / 2,
                nanoseconds: 999_999_999,
            },
        };
        let next = clock.stamp();
        assert_eq!(next.seconds, u64::MAX / 2 + 1);
        assert_eq!(next.nanoseconds, 0);
    }

    #[test]
    fn the_txt_records_are_the_six_is04_names() {
        let counters = Counters {
            node: 1,
            device: 2,
            source: 3,
            flow: 4,
            sender: 5,
            receiver: 6,
        };
        assert_eq!(
            counters.txt_records(),
            [
                ("ver_slf", 1),
                ("ver_dvc", 2),
                ("ver_src", 3),
                ("ver_flw", 4),
                ("ver_snd", 5),
                ("ver_rcv", 6),
            ]
        );
    }
}
