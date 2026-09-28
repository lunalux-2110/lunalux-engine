//! Viewer windows: one window per slot, each a TV on the operator's desk
//! (V-05, ADR 0033 §2).
//!
//! The owner, on the bench day of 2026-09-26, having opened LunaLux Viewer
//! from the app grid and watched it close itself:
//!
//! > *"viewer windows that lose their signal shouldnt be prevented from
//! > being opened or shouldnt be closed automatically since it would be
//! > like the operator having a TV just vanish off their desk."*
//!
//! So a slot (`crate::slots`) is still the destination — declared up front,
//! advertised on the node whether or not anything is open (ADR 0018) — and
//! what changes is its window:
//!
//! - **A slot has at most one window, and the window is its own process.**
//!   Separately draggable, separately named, separately closable, which is
//!   what the owner asked for and what one process with a grid of tiles
//!   (M4-14) could not be.
//! - **What a slot shows is a feed held here**, not a process. A route or a
//!   paste sets it, an unroute or "Empty this slot" clears it, and the
//!   window follows by asking ([`Answer`]) — so taking the picture away is
//!   NO SIGNAL in a window that stays, never a window closing.
//! - **Only the operator closes a window.** When one goes, this notices
//!   ([`Viewers::tick`]) and the slot stops receiving, exactly as M6-04
//!   had it: the receiver goes inactive and stays on the node.
//!
//! # Who opens a window
//!
//! Two doors, one window each:
//!
//! - **The operator**, from the app icon. That process asks for a slot
//!   ([`Viewers::free_slot`] — the first with no window, or a new one) and
//!   *is* that slot's window from then on. Nothing here started it, so
//!   nothing here can stop it; it keeps this machine informed by asking
//!   for its feed every half second, which is also how it is known to be
//!   open.
//! - **A controller**, by routing to a slot with no window (M6-04's
//!   convenience, kept). This starts a window through the launcher and the
//!   window claims its slot like any other. A route to a slot whose window
//!   is already open just changes its picture.
//!
//! # Across a restart of Bench
//!
//! A window the operator opened outlives Bench and claims its slot again
//! when Bench is back. A window Bench opened follows Bench down (P-03) and
//! is opened again when N-07 puts its route back. Both need the same
//! pause: for [`STARTUP_GRACE`] after Bench starts, a restored route does
//! not open a window, so a surviving window gets to claim its slot first
//! rather than finding a second window already there.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::launcher::{LaunchedProcess, ProcessState};

/// How long a window may go without asking before it is taken to have
/// closed. Windows ask every half second ([`ASK_EVERY`]), so this is six
/// missed questions — generous for a window busy opening its GPU, short
/// enough that a closed window stops the receiver within a status tick.
pub const CLAIM_TTL: Duration = Duration::from_secs(3);

/// How often a window asks for its feed. The window's side of the
/// contract, stated here so both sides read one number.
pub const ASK_EVERY: Duration = Duration::from_millis(500);

/// How long after Bench starts before a route opens a window — see the
/// module docs.
pub const STARTUP_GRACE: Duration = Duration::from_secs(4);

/// Which door a slot's picture came through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// Pasted, or a saved stream, from this machine's own page.
    Manual,
    /// Routed here by a controller over IS-05.
    Nmos,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Manual => "manual",
            Via::Nmos => "nmos",
        }
    }
}

/// What a slot is showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    /// The stream description, whole — what the window joins.
    pub sdp: String,
    pub via: Via,
}

/// A window that has told this machine it is showing a slot.
#[derive(Debug, Clone, Copy)]
struct Claim {
    pid: u32,
    seen: Instant,
}

/// A window this machine started for a route, until it exits.
struct Child {
    process: Box<dyn LaunchedProcess>,
    /// The last thing it said on stderr, for the sentence when it could not
    /// open at all.
    last_words: Arc<Mutex<Option<String>>>,
    /// Whether any window has claimed this slot since this one was started.
    /// A child that exits without one never opened.
    claimed: bool,
}

#[derive(Default)]
struct Slot {
    feed: Option<Feed>,
    claim: Option<Claim>,
    child: Option<Child>,
    /// A feed arrived and there is no window to show it: open one.
    wants_window: bool,
    /// A window is being started for this slot right now, by whoever took
    /// the request ([`Viewers::take_open`]) — so a route and the status
    /// tick arriving together start one window, not two.
    opening: bool,
    /// What the window last said it could not do with its feed.
    problem: Option<String>,
}

/// Something [`Viewers::tick`] found that the host has to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Happened {
    /// A window has gone. `was_showing` is whether it had a feed, which is
    /// what makes it worth telling the node and the operator about.
    Closed { slot: String, was_showing: bool },
    /// A window this machine started exited without ever opening.
    CouldNotOpen { slot: String, why: Option<String> },
    /// A window this machine started had opened, and then stopped on its
    /// own with an error or a crash (LX-12) — not the operator closing it,
    /// which exits cleanly. `why` is said in Connections.
    Stopped { slot: String, why: String },
}

/// Whether a window may be the one showing a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claimed {
    /// It is, from now on.
    Yours,
    /// Another window already is, and is still asking.
    Taken { by: u32 },
}

/// What a slot's window is told each time it asks: what to show, and
/// whether it is still the window for this slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub claimed: Claimed,
    pub feed: Option<Feed>,
}

/// One slot's window as the page draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    pub feed: Option<Feed>,
    /// A window is open — or one this machine started is still opening.
    pub open: bool,
    pub problem: Option<String>,
}

/// Every slot's feed and window.
pub struct Viewers {
    slots: HashMap<String, Slot>,
    started: Instant,
}

impl Viewers {
    pub fn new(started: Instant) -> Self {
        Self {
            slots: HashMap::new(),
            started,
        }
    }

    /// Show `feed` in `slot` from now on, or nothing. `true` if that
    /// changed what the slot was showing.
    ///
    /// A feed with no window to show it asks for one, which the host opens
    /// through [`Viewers::take_open`] at once or [`Viewers::take_due`] on
    /// the next tick. Taking the feed away asks for nothing: the window, if
    /// there is one, shows NO SIGNAL and stays.
    pub fn set_feed(&mut self, slot: &str, feed: Option<Feed>, now: Instant) -> bool {
        let entry = self.slots.entry(slot.to_string()).or_default();
        let changed = entry.feed != feed;
        entry.problem = None;
        entry.wants_window = feed.is_some() && !entry.has_window(now);
        entry.feed = feed;
        changed
    }

    /// Whether `slot` should have a window started for it right now — it
    /// wants one and has none — and if so, the caller is the one starting
    /// it: the request is taken, so nobody else starts a second. Follow
    /// with [`Viewers::started`] or [`Viewers::could_not_start`].
    ///
    /// For a controller's route as it arrives. A route that was already on
    /// the node when Bench started goes through [`Viewers::take_due`]
    /// instead, which waits out [`STARTUP_GRACE`].
    pub fn take_open(&mut self, slot: &str, now: Instant) -> bool {
        let Some(entry) = self.slots.get_mut(slot) else {
            return false;
        };
        if !entry.wants_window || entry.has_window(now) {
            return false;
        }
        entry.wants_window = false;
        entry.opening = true;
        true
    }

    /// Every slot [`Viewers::take_open`] would say yes to, taken — once
    /// Bench has been up long enough for a window that outlived its last
    /// run to have claimed its slot first.
    pub fn take_due(&mut self, now: Instant) -> Vec<String> {
        if now.saturating_duration_since(self.started) < STARTUP_GRACE {
            return Vec::new();
        }
        let names: Vec<String> = self.slots.keys().cloned().collect();
        names
            .into_iter()
            .filter(|name| self.take_open(name, now))
            .collect()
    }

    /// Starting a window for `slot` failed before there was a process. It
    /// is not retried: the slot stops showing, and the host says why.
    pub fn could_not_start(&mut self, slot: &str) {
        if let Some(entry) = self.slots.get_mut(slot) {
            entry.opening = false;
            entry.feed = None;
        }
    }

    /// Ask for a window for `slot` whether or not it has a feed — the
    /// page's "Open a window" button. `false` if it already has one.
    pub fn want_window(&mut self, slot: &str, now: Instant) -> bool {
        let entry = self.slots.entry(slot.to_string()).or_default();
        if entry.has_window(now) {
            return false;
        }
        entry.wants_window = true;
        true
    }

    /// Hand `slot` the window this machine has just started for it.
    pub fn started(
        &mut self,
        slot: &str,
        process: Box<dyn LaunchedProcess>,
        last_words: Arc<Mutex<Option<String>>>,
    ) {
        let entry = self.slots.entry(slot.to_string()).or_default();
        entry.wants_window = false;
        entry.opening = false;
        entry.child = Some(Child {
            process,
            last_words,
            claimed: false,
        });
    }

    /// A window says it is showing `slot`. Also its heartbeat: every
    /// question a window asks is a claim, so a window that stops asking
    /// stops being the slot's window after [`CLAIM_TTL`].
    pub fn claim(&mut self, slot: &str, pid: u32, now: Instant) -> Claimed {
        let entry = self.slots.entry(slot.to_string()).or_default();
        if let Some(claim) = entry.claim {
            if claim.pid != pid && now.saturating_duration_since(claim.seen) < CLAIM_TTL {
                return Claimed::Taken { by: claim.pid };
            }
        }
        entry.claim = Some(Claim { pid, seen: now });
        entry.wants_window = false;
        if let Some(child) = entry.child.as_mut() {
            child.claimed = true;
        }
        Claimed::Yours
    }

    /// [`Viewers::claim`], and what to show.
    pub fn ask(&mut self, slot: &str, pid: u32, problem: Option<String>, now: Instant) -> Answer {
        let claimed = self.claim(slot, pid, now);
        let entry = self.slots.entry(slot.to_string()).or_default();
        if claimed == Claimed::Yours {
            entry.problem = problem;
        }
        Answer {
            claimed,
            feed: entry.feed.clone(),
        }
    }

    /// A window says it is closing. Only the window that holds the claim
    /// can give it up.
    pub fn release(&mut self, slot: &str, pid: u32) -> bool {
        let Some(entry) = self.slots.get_mut(slot) else {
            return false;
        };
        if entry.claim.is_some_and(|claim| claim.pid == pid) {
            entry.claim = None;
            return true;
        }
        false
    }

    /// The first of `declared` with no window, for a window that is opening
    /// and needs a slot to be.
    pub fn free_slot<'a>(&self, declared: &'a [String], now: Instant) -> Option<&'a String> {
        declared.iter().find(|name| {
            self.slots
                .get(name.as_str())
                .is_none_or(|entry| !entry.has_window(now))
        })
    }

    /// `from` is called `to` from now on. Its window moves with it; so does
    /// a picture this machine put there. A route does not: it was made to
    /// a destination that no longer exists under that name, so the window
    /// shows NO SIGNAL until something is routed to the new one.
    pub fn rename(&mut self, from: &str, to: &str) {
        let Some(mut entry) = self.slots.remove(from) else {
            return;
        };
        if entry
            .feed
            .as_ref()
            .is_some_and(|feed| feed.via == Via::Nmos)
        {
            entry.feed = None;
        }
        self.slots.insert(to.to_string(), entry);
    }

    /// `slot` is no longer one of this machine's: stop the window this
    /// machine started for it, if any, and forget it. A window the operator
    /// opened finds out the next time it asks, and closes.
    pub fn forget(&mut self, slot: &str) {
        if let Some(mut entry) = self.slots.remove(slot) {
            if let Some(child) = entry.child.as_mut() {
                child.process.kill();
            }
        }
    }

    /// What each window is doing, for the page.
    pub fn state(&self, slot: &str, now: Instant) -> WindowState {
        match self.slots.get(slot) {
            Some(entry) => WindowState {
                feed: entry.feed.clone(),
                open: entry.has_window(now),
                problem: entry.problem.clone(),
            },
            None => WindowState {
                feed: None,
                open: false,
                problem: None,
            },
        }
    }

    /// Notices what happened without anybody saying: windows that stopped
    /// asking, and windows this machine started that exited. Called on the
    /// host's status tick, followed by [`Viewers::take_due`] for the slots
    /// that are owed a window.
    pub fn tick(&mut self, now: Instant) -> Vec<Happened> {
        let mut happened = Vec::new();
        for (name, entry) in &mut self.slots {
            // A child is reaped first, so that a window this machine
            // started and the operator closed counts as closed below.
            if let Some(child) = entry.child.as_mut() {
                if let ProcessState::Exited { code } = child.process.poll() {
                    let child = entry.child.take().expect("just matched");
                    let last_words = child.last_words.lock().unwrap().clone();
                    if !child.claimed && entry.claim.is_none() {
                        happened.push(Happened::CouldNotOpen {
                            slot: name.clone(),
                            why: why_it_stopped(code, last_words),
                        });
                        entry.feed = None;
                        continue;
                    }
                    // LX-12: a window that had opened and then died is not
                    // one the operator closed. Said as what happened, at
                    // once, rather than read three seconds later as a
                    // close.
                    if code != Some(0) {
                        happened.push(Happened::Stopped {
                            slot: name.clone(),
                            why: why_it_stopped(code, last_words).unwrap_or_else(|| {
                                format!("it exited with status {}.", code.unwrap_or(-1))
                            }),
                        });
                        entry.feed = None;
                        entry.claim = None;
                        entry.problem = None;
                        continue;
                    }
                }
            }
            if entry
                .claim
                .is_some_and(|claim| now.saturating_duration_since(claim.seen) >= CLAIM_TTL)
            {
                entry.claim = None;
            }
            let was_open = entry.claim.is_some() || entry.child.is_some() || entry.opening;
            if !was_open && entry.feed.is_some() && !entry.wants_window {
                // It had a window, and a feed, and now it has neither
                // window nor a request for one: somebody closed it.
                happened.push(Happened::Closed {
                    slot: name.clone(),
                    was_showing: true,
                });
                entry.feed = None;
                entry.problem = None;
            }
        }
        happened
    }
}

impl Slot {
    /// A window is showing this slot, or one this machine started is still
    /// on its way.
    fn has_window(&self, now: Instant) -> bool {
        self.claim
            .is_some_and(|claim| now.saturating_duration_since(claim.seen) < CLAIM_TTL)
            || self.child.is_some()
            || self.opening
    }
}

/// What to say about a window that stopped, given how it exited and the
/// last line it wrote.
///
/// No exit code means a signal ended it. The window's own last line is
/// then whatever it was doing — "codec loaded", not a reason — so the
/// sentence is the crash itself (LX-12: the bench-day viewer died in the
/// Vulkan loader, and its last words were the codec's name).
fn why_it_stopped(code: Option<i32>, last_words: Option<String>) -> Option<String> {
    match code {
        None => Some(
            "the viewer crashed. Open the window again from Connections; \
             if it keeps happening, the crash report names where."
                .to_string(),
        ),
        Some(_) => last_words,
    }
}

/// The next `Viewer N` not already taken — what a window opened from the
/// app icon is called when every slot already has one (V-05: "each further
/// window is the next name").
pub fn next_name(taken: &[String]) -> String {
    (1..)
        .map(|n| format!("Viewer {n}"))
        .find(|name| !taken.iter().any(|t| t == name))
        .expect("an unbounded range has a free number")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(via: Via) -> Feed {
        Feed {
            sdp: "v=0\r\n".to_string(),
            via,
        }
    }

    /// Past the startup grace, so a route opens a window at once.
    fn up(viewers: &Viewers) -> Instant {
        viewers.started + STARTUP_GRACE
    }

    struct Fake(Arc<Mutex<ProcessState>>);

    impl LaunchedProcess for Fake {
        fn poll(&mut self) -> ProcessState {
            *self.0.lock().unwrap()
        }
        fn kill(&mut self) {
            *self.0.lock().unwrap() = ProcessState::Exited { code: None };
        }
    }

    fn child() -> (Box<dyn LaunchedProcess>, Arc<Mutex<ProcessState>>) {
        let state = Arc::new(Mutex::new(ProcessState::Running));
        (Box::new(Fake(Arc::clone(&state))), state)
    }

    #[test]
    fn a_route_to_a_slot_with_no_window_asks_for_one() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        assert!(viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now));
        assert!(viewers.take_open("Viewer 1", now));
        // Taken: a status tick arriving at the same moment starts nothing.
        assert!(viewers.take_due(now).is_empty());
        assert!(viewers.tick(now).is_empty());
        assert!(
            viewers.state("Viewer 1", now).open,
            "a window is on its way"
        );
    }

    #[test]
    fn a_route_to_a_slot_whose_window_is_open_only_changes_its_picture() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        assert_eq!(viewers.claim("Viewer 1", 42, now), Claimed::Yours);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        assert!(!viewers.take_open("Viewer 1", now));
        assert!(viewers.tick(now).is_empty());
        let answer = viewers.ask("Viewer 1", 42, None, now);
        assert_eq!(answer.feed, Some(feed(Via::Nmos)));
    }

    /// The owner's words, as a test: unrouting is NO SIGNAL in a window
    /// that stays.
    #[test]
    fn unrouting_leaves_the_window_open_and_empty() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.claim("Viewer 1", 42, now);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        viewers.set_feed("Viewer 1", None, now);
        let later = now + ASK_EVERY;
        let answer = viewers.ask("Viewer 1", 42, None, later);
        assert_eq!(answer.claimed, Claimed::Yours);
        assert_eq!(answer.feed, None);
        assert!(
            viewers.tick(later).is_empty(),
            "nothing closes and nothing opens"
        );
        assert!(viewers.state("Viewer 1", later).open);
    }

    #[test]
    fn a_window_that_stops_asking_was_closed_and_the_slot_stops_receiving() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.claim("Viewer 1", 42, now);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        assert!(viewers.tick(now + CLAIM_TTL / 2).is_empty());
        assert_eq!(
            viewers.tick(now + CLAIM_TTL),
            [Happened::Closed {
                slot: "Viewer 1".into(),
                was_showing: true
            }]
        );
        // And the slot does not reopen a window on its own afterwards: the
        // operator closed it, and closing is the operator's.
        assert!(viewers.tick(now + CLAIM_TTL * 2).is_empty());
        assert_eq!(viewers.state("Viewer 1", now).feed, None);
    }

    #[test]
    fn an_empty_window_closing_is_nothing_to_report() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.claim("Viewer 1", 42, now);
        assert!(viewers.release("Viewer 1", 42));
        assert!(viewers.tick(now).is_empty());
        assert!(!viewers.state("Viewer 1", now).open);
    }

    #[test]
    fn a_second_window_cannot_take_a_slot_that_is_still_open() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        assert_eq!(viewers.claim("Viewer 1", 42, now), Claimed::Yours);
        assert_eq!(
            viewers.claim("Viewer 1", 43, now),
            Claimed::Taken { by: 42 }
        );
        // Only the holder can let go.
        assert!(!viewers.release("Viewer 1", 43));
        // A window that stopped asking has gone, and its slot is free.
        assert_eq!(
            viewers.claim("Viewer 1", 43, now + CLAIM_TTL),
            Claimed::Yours
        );
    }

    #[test]
    fn a_window_opening_from_the_app_takes_the_first_free_slot_then_a_new_one() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        let declared = vec!["Viewer 1".to_string(), "Viewer 2".to_string()];
        assert_eq!(viewers.free_slot(&declared, now).unwrap(), "Viewer 1");
        viewers.claim("Viewer 1", 1, now);
        assert_eq!(viewers.free_slot(&declared, now).unwrap(), "Viewer 2");
        viewers.claim("Viewer 2", 2, now);
        assert_eq!(viewers.free_slot(&declared, now), None);
        assert_eq!(next_name(&declared), "Viewer 3");
        // A gap left by a deleted slot is filled rather than skipped.
        assert_eq!(next_name(&["Viewer 2".to_string()]), "Viewer 1");
    }

    /// Across a restart of Bench, a window that outlived it gets to claim
    /// its slot before a restored route opens a second one.
    #[test]
    fn a_restored_route_waits_for_a_surviving_window_to_claim_its_slot() {
        let started = Instant::now();
        let mut viewers = Viewers::new(started);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), started);
        assert!(viewers.take_due(started).is_empty());
        // The surviving window asks, inside the grace, and keeps asking.
        viewers.ask("Viewer 1", 42, None, started + ASK_EVERY);
        viewers.ask("Viewer 1", 42, None, started + STARTUP_GRACE);
        assert!(viewers.tick(started + STARTUP_GRACE).is_empty());
        assert!(viewers.take_due(started + STARTUP_GRACE).is_empty());
        assert_eq!(
            viewers
                .ask("Viewer 1", 42, None, started + STARTUP_GRACE)
                .feed,
            Some(feed(Via::Nmos)),
            "and it is the window the restored route shows in"
        );

        // With no surviving window the route opens one once the grace is up.
        let mut viewers = Viewers::new(started);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), started);
        assert_eq!(viewers.take_due(started + STARTUP_GRACE), ["Viewer 1"]);
    }

    #[test]
    fn a_window_that_exits_without_opening_says_why_and_is_not_retried() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        let (process, state) = child();
        let words = Arc::new(Mutex::new(Some("no GPU adapter".to_string())));
        viewers.started("Viewer 1", process, words);
        assert!(viewers.tick(now).is_empty(), "opening is not a failure");
        assert!(viewers.state("Viewer 1", now).open);
        *state.lock().unwrap() = ProcessState::Exited { code: Some(1) };
        assert_eq!(
            viewers.tick(now),
            [Happened::CouldNotOpen {
                slot: "Viewer 1".into(),
                why: Some("no GPU adapter".into())
            }]
        );
        assert!(viewers.tick(now).is_empty(), "no retry loop");
    }

    #[test]
    fn a_started_window_that_crashes_after_opening_says_so() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        let (process, state) = child();
        let words = Arc::new(Mutex::new(Some("codec loaded: PyroWave".to_string())));
        viewers.started("Viewer 1", process, words);
        viewers.ask("Viewer 1", 42, None, now);
        *state.lock().unwrap() = ProcessState::Exited { code: None };
        let happened = viewers.tick(now);
        let [Happened::Stopped { slot, why }] = happened.as_slice() else {
            panic!("a crash is not a close: {happened:?}");
        };
        assert_eq!(slot, "Viewer 1");
        assert!(why.starts_with("the viewer crashed"), "{why}");
        assert!(
            !why.contains("codec loaded"),
            "last words are not a reason: {why}"
        );
        assert!(!viewers.state("Viewer 1", now).open);
        assert!(viewers.tick(now).is_empty(), "said once, and not reopened");
    }

    #[test]
    fn a_started_window_that_fails_after_opening_says_its_own_words() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        let (process, state) = child();
        let words = Arc::new(Mutex::new(Some("no GPU adapter".to_string())));
        viewers.started("Viewer 1", process, words);
        viewers.ask("Viewer 1", 42, None, now);
        *state.lock().unwrap() = ProcessState::Exited { code: Some(1) };
        assert_eq!(
            viewers.tick(now),
            [Happened::Stopped {
                slot: "Viewer 1".into(),
                why: "no GPU adapter".into()
            }]
        );
    }

    #[test]
    fn a_started_window_the_operator_closes_is_a_close_not_a_failure() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.set_feed("Viewer 1", Some(feed(Via::Nmos)), now);
        let (process, state) = child();
        viewers.started("Viewer 1", process, Arc::new(Mutex::new(None)));
        viewers.ask("Viewer 1", 42, None, now);
        viewers.release("Viewer 1", 42);
        *state.lock().unwrap() = ProcessState::Exited { code: Some(0) };
        assert_eq!(
            viewers.tick(now),
            [Happened::Closed {
                slot: "Viewer 1".into(),
                was_showing: true
            }]
        );
    }

    #[test]
    fn a_rename_keeps_the_window_and_its_own_picture_but_not_a_route() {
        let mut viewers = Viewers::new(Instant::now());
        let now = up(&viewers);
        viewers.claim("Viewer 1", 42, now);
        viewers.set_feed("Viewer 1", Some(feed(Via::Manual)), now);
        viewers.rename("Viewer 1", "Program");
        assert!(viewers.state("Program", now).open);
        assert_eq!(viewers.state("Program", now).feed, Some(feed(Via::Manual)));
        assert!(!viewers.state("Viewer 1", now).open);

        viewers.set_feed("Program", Some(feed(Via::Nmos)), now);
        viewers.rename("Program", "Confidence");
        assert_eq!(viewers.state("Confidence", now).feed, None);
        assert!(
            viewers.tick(now).is_empty(),
            "the window stays, showing NO SIGNAL"
        );
    }
}
