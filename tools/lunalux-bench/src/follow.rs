//! A route follows its sender (N-31).
//!
//! A receiver fits itself to the transport file it was patched with: its
//! packet buffers from `MAXUDP`, its decoder from the media type, its
//! raster from `width`/`height`. So a sender whose description changes
//! under a running route — large packets ticked on a wall's output, an OBS
//! output switched to PyroWave, a raster changed — leaves every receiver
//! it feeds decoding the new stream by the old description. The owner saw
//! exactly that on bench day 3: a Viewer that "turned into a strobing grey
//! rectangle" until it was unpatched and patched again by hand.
//!
//! The engine that hosts a sender is the one place that sees its
//! description change the moment it does — it is this process's own node —
//! so this engine, and only this one, hands the new file to every receiver
//! listening to it, within a second. Nothing is asked of the network to
//! notice the change: the node's own transport files are read every
//! [`LOOK_EVERY`], in process.
//!
//! **One owner per route.** A pattern row's Apply already hands its
//! receivers the new file before the new stream starts (UI-07's routes
//! first), so while Apply is at work on a row its sender is held, and this
//! leaves it alone. Any receiver this controller already handed a file
//! describing the same stream is left alone too ([`Connections::holds`]):
//! a re-patch is a re-join, and a re-join is a hitch on somebody's wall.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::connections::{listeners_of, sends_to, Connections, LocalMedia, Routing};
use crate::demo::same_stream;

/// How often this machine's own senders' transport files are read. The
/// brief's bound is a second from the change to the receiver's PATCH, and
/// a PATCH with its settle takes about half of that.
pub const LOOK_EVERY: Duration = Duration::from_millis(200);

/// One sender's description that changed, as [`Watch::look`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub sender_id: String,
    /// Where it sent before, as a receiver's `listening_to` spells it.
    pub was_sending_to: Option<String>,
    pub sdp: String,
}

/// What each of this machine's senders was last described as, by IS-04 id.
///
/// A sender that leaves the node is remembered: a wall's output restarting
/// in large packets, or a row stopping for Apply, may be off the node for a
/// moment, and what it comes back as is still a change to its routes.
#[derive(Debug, Default)]
pub struct Watch {
    known: HashMap<String, String>,
    /// The senders on the node at the last look, sorted.
    roster: Vec<String>,
}

impl Watch {
    /// Whether the set of senders on the node differs from the last call's
    /// — one came or went, so the controller's view is worth a fresh pass.
    pub fn roster_moved<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) -> bool {
        let mut now: Vec<String> = ids.into_iter().map(str::to_string).collect();
        now.sort();
        let moved = now != self.roster;
        self.roster = now;
        moved
    }

    /// One look at `senders` — `(id, transport file)` for every sender on
    /// the node now. Returns the ones whose stream is described differently
    /// from last time, the `o=` line aside (its session id is new on every
    /// run and no receiver fits itself to it). A sender seen for the first
    /// time is learned, not a change: nothing can have been patched with a
    /// description this engine has not yet published.
    pub fn look(&mut self, senders: impl IntoIterator<Item = (String, String)>) -> Vec<Changed> {
        let mut changed = Vec::new();
        for (id, sdp) in senders {
            match self.known.get_mut(&id) {
                None => {
                    self.known.insert(id, sdp);
                }
                Some(known) if same_stream(known, &sdp) => *known = sdp,
                Some(known) => {
                    changed.push(Changed {
                        sender_id: id,
                        was_sending_to: sends_to(known),
                        sdp: sdp.clone(),
                    });
                    *known = sdp;
                }
            }
        }
        changed
    }
}

/// The senders whose routes something else is moving right now, by the
/// key their host registered them under: a pattern row's Apply, start to
/// finish ([`Held::during`]).
#[derive(Debug, Default)]
pub struct Held {
    ids: Mutex<HashSet<String>>,
}

impl Held {
    /// Holds the sender registered as `id` (its node key) until the
    /// returned guard is dropped.
    pub fn during(self: &Arc<Self>, id: &str) -> HeldGuard {
        self.lock().insert(id.to_string());
        HeldGuard {
            held: Arc::clone(self),
            id: id.to_string(),
        }
    }

    pub fn holds(&self, id: &str) -> bool {
        self.lock().contains(id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.ids.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Releases a [`Held`] sender when dropped.
#[derive(Debug)]
pub struct HeldGuard {
    held: Arc<Held>,
    id: String,
}

impl Drop for HeldGuard {
    fn drop(&mut self) {
        self.held.lock().remove(&self.id);
    }
}

/// What handing one changed description to its receivers came to, a
/// sentence per receiver — for the log.
pub fn follow(
    connections: &Connections,
    routing: &Routing,
    change: &Changed,
    local_media: &LocalMedia,
) -> Vec<String> {
    let Some(self_key) = routing
        .nodes
        .iter()
        .find(|node| node.is_self)
        .map(|node| node.key.clone())
    else {
        return Vec::new();
    };
    let listeners: Vec<_> =
        listeners_of(routing, &change.sender_id, change.was_sending_to.as_deref())
            .into_iter()
            .filter(|listener| {
                !connections.holds(&listener.to_node, &listener.receiver_id, &change.sdp)
            })
            .collect();
    // All at once: each waits on its own device to settle, and the stream
    // is described wrongly to every one still waiting.
    std::thread::scope(|scope| {
        let running: Vec<_> = listeners
            .iter()
            .map(|listener| {
                let self_key = &self_key;
                scope.spawn(move || {
                    let began = Instant::now();
                    let outcome = connections.repatch_picture(
                        self_key,
                        &change.sender_id,
                        &listener.to_node,
                        &listener.receiver_id,
                        &change.sdp,
                        local_media,
                    );
                    log_follow(listener, change, &outcome, began.elapsed());
                    match outcome {
                        Ok(message) => format!(
                            "Its description changed, so {} was handed the new one ({} ms). \
                             {message}",
                            listener.name,
                            began.elapsed().as_millis()
                        ),
                        Err(problem) => format!(
                            "Its description changed, and {} could not be handed the new one: \
                             {problem}",
                            listener.name
                        ),
                    }
                })
            })
            .collect();
        running
            .into_iter()
            .map(|done| {
                done.join()
                    .unwrap_or_else(|_| "the re-patch thread panicked".to_string())
            })
            .collect()
    })
}

/// One `follow` event in the run log per receiver handed a new file.
fn log_follow(
    listener: &crate::connections::Listener,
    change: &Changed,
    outcome: &Result<String, String>,
    took: Duration,
) {
    if !lunalux_log::is_on() {
        return;
    }
    let event = lunalux_log::event("follow")
        .about(&listener.receiver_id)
        .field("sender", change.sender_id.as_str())
        .field("to_node", listener.to_node.as_str())
        .field("receiver", listener.receiver_id.as_str())
        .field("took_ms", took.as_millis() as u64);
    match outcome {
        Ok(message) => event.field("made", true).message(message.clone()).emit(),
        Err(reason) => event.field("made", false).message(reason.clone()).emit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdp(width: u32, max_udp: Option<u32>, session: &str) -> String {
        let maxudp = max_udp.map_or(String::new(), |m| format!(";MAXUDP={m}"));
        format!(
            "v=0\r\no=- {session} 1 IN IP4 10.0.0.155\r\ns=wall\r\nt=0 0\r\n\
             m=video 20002 RTP/AVP 96\r\nc=IN IP4 239.20.2.2/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=fmtp:96 sampling=YCbCr-4:2:2; width={width}; height=1080; \
             exactframerate=60; depth=10; colorimetry=BT709; PM=2110GPM; \
             SSN=ST2110-20:2017; TP=2110TPW{maxudp}\r\n"
        )
    }

    #[test]
    fn a_sender_seen_first_is_learned_and_a_new_session_alone_is_no_change() {
        let mut watch = Watch::default();
        assert!(watch.look([("s".into(), sdp(1920, None, "1"))]).is_empty());
        // A restart with the same stream: a new session id, nothing else.
        assert!(watch.look([("s".into(), sdp(1920, None, "2"))]).is_empty());
    }

    #[test]
    fn large_packets_ticked_is_a_change_and_says_where_it_sent() {
        let mut watch = Watch::default();
        watch.look([("s".into(), sdp(1920, None, "1"))]);
        let changed = watch.look([("s".into(), sdp(1920, Some(8020), "2"))]);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].sender_id, "s");
        assert_eq!(
            changed[0].was_sending_to.as_deref(),
            Some("239.20.2.2:20002")
        );
        assert!(changed[0].sdp.contains("MAXUDP=8020"));
        // Seen once, followed once.
        assert!(watch
            .look([("s".into(), sdp(1920, Some(8020), "2"))])
            .is_empty());
    }

    #[test]
    fn a_sender_that_leaves_and_comes_back_changed_is_still_a_change() {
        let mut watch = Watch::default();
        watch.look([("s".into(), sdp(1920, None, "1"))]);
        assert!(watch.look(Vec::<(String, String)>::new()).is_empty());
        let changed = watch.look([("s".into(), sdp(1280, None, "3"))]);
        assert_eq!(changed.len(), 1);
    }

    #[test]
    fn a_held_sender_is_released_when_its_guard_goes() {
        let held = Arc::new(Held::default());
        {
            let _guard = held.during("s");
            assert!(held.holds("s"));
            assert!(!held.holds("t"));
        }
        assert!(!held.holds("s"));
    }
}
