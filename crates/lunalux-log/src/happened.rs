//! Things an operator would want to know happened (TOOL-09).
//!
//! The owner, on a wall tile flashing black: "we cant lie to the user. if
//! we're dropping frames we need to drop frames … if we could log that
//! somewhere in Settings → System (events dropouts, machine was busy,
//! multiple things going to the same group etc.)". The run log has the
//! evidence for that, but only when someone turned it on beforehand, and
//! in a file a person has to go and read. This is the other half:
//!
//! - **One record kind**, [`Happened`]: when, what, which stream, the
//!   likely cause when the engine can tell, and the detail in a sentence.
//! - **Written always**, not only with the run log on, into a **bounded**
//!   ring of the last [`KEPT`] — the record a person looks at after the
//!   fact, so it cannot depend on having been asked for in advance.
//! - **And the run log when on**, as an `event` record called
//!   [`HAPPENED`], so a run's file carries the same lines beside its
//!   ticks.
//!
//! Human cadence, not media cadence: a record owns `String`s and the ring
//! is behind a `Mutex`. It is for a control-plane thread that has noticed
//! something — never a media thread.

use std::collections::VecDeque;
use std::sync::Mutex;

/// The event tag a [`Happened`] carries in a run log.
pub const HAPPENED: &str = "happened";

/// How many records the ring keeps. A busy afternoon's worth: a route, a
/// sender started, a dropout a minute is well under a thousand in a day.
pub const KEPT: usize = 1000;

/// One thing that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Happened {
    /// This process's count of records, from 1. A reader asks for what is
    /// newer than the last one it saw.
    pub seq: u64,
    /// When, in milliseconds since the Unix epoch.
    pub at_unix_ms: u64,
    /// What happened, as a short phrase: "Dropout", "Sender stopped".
    pub what: String,
    /// The stream or thing it happened to, by its name. Empty when it is
    /// about the machine itself (its clock, its CPU).
    pub stream: String,
    /// Why, when the engine can tell. `None` is "not known" — never a
    /// guess dressed up as a cause.
    pub cause: Option<String>,
    /// The rest, in a sentence: how long, how many frames, from what to
    /// what.
    pub detail: String,
}

struct Ring {
    next: u64,
    kept: VecDeque<Happened>,
}

static RING: Mutex<Ring> = Mutex::new(Ring {
    next: 1,
    kept: VecDeque::new(),
});

/// Records that something happened: into the ring always, and into the
/// run log when it is on. Returns the record's number.
pub fn happened(
    what: impl Into<String>,
    stream: impl Into<String>,
    cause: Option<String>,
    detail: impl Into<String>,
) -> u64 {
    let record = {
        let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
        let record = Happened {
            seq: ring.next,
            at_unix_ms: crate::clock::unix_ms(),
            what: what.into(),
            stream: stream.into(),
            cause,
            detail: detail.into(),
        };
        ring.next += 1;
        if ring.kept.len() == KEPT {
            ring.kept.pop_front();
        }
        ring.kept.push_back(record.clone());
        record
    };
    if crate::is_on() {
        let mut event = crate::event(HAPPENED)
            .about(&record.stream)
            .message(record.detail.clone())
            .field("what", record.what.clone())
            .field("seq", record.seq);
        if let Some(cause) = &record.cause {
            event = event.field("cause", cause.clone());
        }
        event.emit();
    }
    record.seq
}

/// What the ring holds that is newer than `after`, newest first, at most
/// `limit` of them.
pub fn recent(after: u64, limit: usize) -> Vec<Happened> {
    let ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    ring.kept
        .iter()
        .rev()
        .take_while(|h| h.seq > after)
        .take(limit)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written whether or not the log is on, kept newest first, numbered, and bounded:
    /// the oldest goes when the ring is full.
    #[test]
    fn the_ring_keeps_the_newest_and_counts_on() {
        let first = happened(
            "Dropout",
            "SDI 1",
            Some("Two senders".into()),
            "Black for 1.0 s.",
        );
        let second = happened("Sender started", "Pattern 1", None, "To 239.1.1.1:5004.");
        assert!(second > first);
        let newest = recent(first - 1, 10);
        assert_eq!(newest[0].seq, second);
        assert_eq!(newest[0].what, "Sender started");
        assert_eq!(newest[1].cause.as_deref(), Some("Two senders"));
        assert!(
            recent(second, 10).is_empty(),
            "nothing is newer than the newest"
        );

        for n in 0..KEPT + 5 {
            happened("Route made", format!("tile {n}"), None, "");
        }
        let all = recent(0, usize::MAX);
        assert_eq!(all.len(), KEPT, "bounded");
        assert_eq!(all[0].stream, format!("tile {}", KEPT + 4));
        assert!(all.iter().all(|h| h.seq > second), "the oldest went first");
        assert_eq!(recent(0, 3).len(), 3);
    }
}
