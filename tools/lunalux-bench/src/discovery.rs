//! What is on this network, without anybody typing an address.
//!
//! `lunalux_nmos::discovery` finds the nodes; this decides what a bench
//! wants to know about them and keeps that up to date without hammering
//! anything. For each node found: its name, where it is, which version of
//! the Node API it speaks, and — the answer that makes it useful — how
//! many senders and receivers it actually has, read with the same client
//! that has driven the bench converter since M2-08.
//!
//! **This is not the manual device setting.** `device.address` and
//! everything R-01 and R-03 built stay exactly as they were, because a
//! network with no discovery at all is still a network LunaLux has to work
//! on. This is the list beside it.
//!
//! # Why the peek is cheap
//!
//! Reading nine senders and nine receivers off a node is two HTTP requests
//! and a few tens of kilobytes. Doing that to every node on a bench every
//! few seconds — which is what a naive controller does — is what the
//! `ver_*` TXT counters exist to prevent. So:
//!
//! - A node's lists are re-read when its **advertisement changes**, which
//!   is what a counter moving looks like from here
//!   ([`lunalux_nmos::NodeBrowser::generation`]).
//! - A node that publishes **no counters** cannot say when it changed, so
//!   it is re-read on a slow timer instead ([`SLOW_POLL`]). That is the
//!   fallback, not the normal path.
//! - Nothing is read under a lock, and each node is published as it is
//!   read, so one device that has been unplugged cannot hold up the rest
//!   of the list.
//!
//! # Which network is looked at (ADR 0020, R-30)
//!
//! One: the NMOS link this machine advertises its own node on. Browsing
//! narrows with advertising, because a node on a network we do not
//! advertise on is one we cannot route video to anyway — that is where
//! R-26's phantom entries came from, two Macs finding each other perfectly
//! over Wi-Fi while the Thunderbolt bridge that was meant to carry the
//! video was not working. An operator who wants to look somewhere else
//! changes the NMOS link in Settings.
//!
//! A machine with no usable link does not browse at all, and
//! [`NodeDirectory::not_looking`] is how it says so — a blank list with no
//! explanation is the state this module exists to prevent.

use std::collections::{HashMap, HashSet};
use std::net::ToSocketAddrs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_nmos::discovery::DiscoveredNode;
use lunalux_nmos::dnssd::{DnsSdError, InterfaceIndex};
use lunalux_nmos::health::{self, NodeCondition};
use lunalux_nmos::{dnssd, NmosError, NodeBrowser, TcpTransport};

use crate::advertise::Advertisement;

/// How often the directory looks at whether anything changed. Cheap: an
/// atomic read unless the network moved.
const TICK: Duration = Duration::from_millis(500);

/// How often a node that publishes no `ver_*` counters is re-read anyway.
///
/// Slow on purpose. A node that cannot say when it changed is a node whose
/// changes we will hear about late, and that is the right trade against
/// polling every device on a bench for the sake of the one that is quiet.
const SLOW_POLL: Duration = Duration::from_secs(30);

/// How long after the browse could not be started before trying again.
///
/// R-24: the daemon being down, or an interface being mid-flap, used to
/// end discovery for the life of the process. Five seconds is slow enough
/// to cost nothing and quick enough that an operator who has just plugged
/// something back in does not notice the gap.
const BROWSER_RESTART: Duration = Duration::from_secs(5);

/// How patient a peek at one node is.
///
/// Much shorter than [`lunalux_nmos::DEFAULT_TIMEOUT`], because this
/// happens to every node on the network in turn: a device that was
/// announced and then unplugged must cost a couple of seconds, not the
/// five a foreground request can afford.
const PEEK_TIMEOUT: Duration = Duration::from_millis(1500);

/// How patient one look at a node that has gone quiet is.
///
/// The same patience as a peek, and for the same reason: a box that is not
/// answering must cost a second or two of a background thread, never the
/// five a foreground request can afford.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long after a look at a remembered node before the next one, and the
/// ceiling that doubling stops at.
///
/// The first look happens the moment a node stops being advertised, which
/// is when an operator is most likely to be staring at the tab wondering
/// where their converter went. After that it backs off — 5 s, 10 s, 20 s
/// and so on to a five-minute ceiling, which is **twelve requests an hour
/// for a box nobody has dismissed**. That is the bound R-25 asks for: a
/// dead device is a thing to be told about once and reminded of rarely,
/// not a source of load or of a log line every tick.
const PROBE_BACKOFF_FIRST: Duration = Duration::from_secs(5);
const PROBE_BACKOFF_MAX: Duration = Duration::from_secs(300);

/// How long a node stays remembered after it stops being advertised,
/// before this session simply forgets it the way an operator's own
/// "Forget this node" does (R-27's bound on R-25's memory).
///
/// Three unanswered probes at [`PROBE_BACKOFF_MAX`] — fifteen minutes —
/// is long enough that a box mid-reboot has had every reasonable chance to
/// answer, and short enough that a bench that gets rearranged does not
/// carry a growing list of rows for boxes nobody unplugged so much as
/// moved to a different network. Nothing here bounds `HashMap` growth by
/// count, because there is no scenario on a bench where that is the risk:
/// this is about a list an operator reads staying a list an operator would
/// recognise, not about memory.
const MISSING_FORGET_AFTER: Duration = Duration::from_secs(900);

/// One discovered node, as the bench shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSummary {
    /// The name the node advertises itself under.
    pub name: String,
    /// `IP-Video-Converter-3x3G.local:8090` — nothing typed anywhere.
    pub endpoint: String,
    pub host: String,
    pub port: u16,
    /// Every Node API version the node offers, as its TXT record spells
    /// them.
    pub api_versions: Vec<String>,
    /// The one LunaLux would speak to it, or `None` when there is nothing
    /// in common.
    pub api_version: Option<String>,
    /// How many of this machine's interfaces see it. Two or three means
    /// one node reachable several ways — not several nodes.
    pub interfaces: usize,
    /// Whether this is the node this copy of Bench is advertising.
    pub is_self: bool,
    /// Whether the node's API answered when last asked.
    pub reachable: bool,
    /// What it has, when it answered.
    pub senders: Option<usize>,
    pub receivers: Option<usize>,
    /// Whether the node publishes `ver_*` counters — false means this list
    /// is refreshed on a timer for it rather than when it says so.
    pub publishes_counters: bool,
    /// One sentence about this node, for a person.
    pub note: String,
}

/// A node this session has seen and can no longer see, and what it is
/// doing now that somebody has gone and asked it.
///
/// This is the row R-25 exists for. Discovery on its own reports what is
/// on the network *now*, so a converter whose control software falls over
/// — and which therefore stops advertising — simply vanishes from the
/// list, indistinguishable from one that was never plugged in. It is not
/// the same thing at all, and the difference is exactly what an operator
/// needs: this machine was talking to that box minutes ago, and can go and
/// find out what it says for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingNode {
    /// The name it advertised itself under, while it still was.
    pub name: String,
    /// Where it was — an address rather than a `.local.` name wherever one
    /// could be resolved while the node was still answering, because the
    /// name is the first thing to go when a box's mDNS stops.
    pub endpoint: String,
    /// What it last was, in the words the list used for it: "9 outputs,
    /// 9 inputs".
    pub was: String,
    /// How long ago it was last seen on the network, in seconds.
    pub last_seen_seconds_ago: u64,
    /// What it is doing now, in one sentence, or that it has not been
    /// asked yet.
    pub note: String,
    /// What to do about it. Empty until it has been looked at.
    pub advice: String,
    /// The status or socket error behind the sentence, for the log.
    pub detail: String,
    /// Which of the four conditions this is (`service-failing`,
    /// `nothing-listening`, `not-answering`, `not-nmos`), or empty before
    /// the first look. Not shown to an operator — it is what a test and a
    /// log line can be precise about.
    pub kind: String,
}

/// Everything the page needs to say about discovery, including that there
/// is none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Directory {
    /// False on a platform with no DNS-SD linked, where an empty list
    /// means "LunaLux cannot look", not "nothing is there" — a difference
    /// worth a sentence rather than a silence.
    pub supported: bool,
    /// Whether the search is running *right now* (R-24).
    ///
    /// [`Directory::supported`] is about the build; this is about the
    /// moment. A browse that failed is restarted rather than abandoned, so
    /// this is normally false for a second or two at a time — but during
    /// those seconds an empty list means "not looking", and a page that
    /// showed it as "nothing out there" would be lying at exactly the
    /// moment an operator is staring at it wondering where their converter
    /// went.
    pub running: bool,
    /// Why the list is empty or stale, when there is a reason.
    pub message: Option<String>,
    pub nodes: Vec<NodeSummary>,
    /// Nodes this session has seen that are not being advertised any more
    /// (R-25). Empty on a bench where nothing has gone away, which is the
    /// normal case — this list is the exception, and the page draws
    /// nothing at all for it until there is something in it.
    pub missing: Vec<MissingNode>,
}

#[derive(Debug, Default)]
struct Shared {
    directory: Mutex<Directory>,
    /// The browser's own view of the same nodes, kept beside the summaries
    /// so a caller that needs to *talk* to one — the controller (M6-05) —
    /// can build a client for it without a second browse. A
    /// [`NodeSummary`] is written for a page to render; this is what
    /// `lunalux_nmos` needs to open a connection.
    found: Mutex<Vec<DiscoveredNode>>,
    /// Nodes the operator has dismissed with "Forget this node".
    ///
    /// A box that has genuinely left the bench should be able to be sent
    /// away rather than nagging forever, and a dismissed node is not
    /// remembered, not looked at, and not shown. It comes back out of here
    /// the moment the network advertises it again: something that has
    /// actually returned is not something anybody is being nagged about.
    dismissed: Mutex<HashSet<String>>,
    stop: AtomicBool,
}

/// The live list of NMOS nodes on this network.
#[derive(Debug)]
pub struct NodeDirectory {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl NodeDirectory {
    /// Starts browsing and keeping the list up to date.
    ///
    /// Never fails: a machine that cannot browse still runs a bench, and
    /// says so in [`Directory::message`] rather than refusing to start.
    /// `advertisement` is this machine's own, so its node can be marked as
    /// itself instead of looking like a stranger.
    ///
    /// `interface` is the NMOS link, and the browse never widens past it
    /// (ADR 0020).
    pub fn start(
        advertisement: Option<Arc<Advertisement>>,
        interface: InterfaceIndex,
    ) -> NodeDirectory {
        let shared = Arc::new(Shared::default());
        {
            let mut directory = shared
                .directory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            directory.supported = dnssd::SUPPORTED;
            if !dnssd::SUPPORTED {
                directory.message = Some(
                    "This build of LunaLux cannot look for devices on the network — name them by \
                     address in Settings."
                        .to_string(),
                );
            }
        }

        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("bench-discovery".into())
                .spawn(move || run(&shared, interface, advertisement.as_deref()))
                .ok()
        };
        if thread.is_none() {
            let mut directory = shared
                .directory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            directory.message =
                Some("LunaLux could not start looking for devices on this network.".to_string());
        }
        NodeDirectory { shared, thread }
    }

    /// A directory that is deliberately not looking, and says why.
    ///
    /// The answer when there is no NMOS link to browse on (R-30). A node
    /// that does not come up is ADR 0020's chosen failure, but an empty
    /// panel with nothing written on it is not: an operator who cannot see
    /// the reason assumes the one that suits them, so the reason is
    /// carried here and drawn where the node list would have been.
    pub fn not_looking(reason: String) -> NodeDirectory {
        let shared = Arc::new(Shared::default());
        {
            let mut directory = shared
                .directory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            directory.supported = dnssd::SUPPORTED;
            directory.running = false;
            directory.message = Some(reason);
        }
        NodeDirectory {
            shared,
            thread: None,
        }
    }

    /// The list as it stands.
    pub fn directory(&self) -> Directory {
        self.shared
            .directory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Stops remembering, looking at, or showing the node called `name`.
    ///
    /// The operator's answer to a row about a box that has genuinely left
    /// the bench. It takes effect on the published list at once rather
    /// than at the next tick, because the button that triggers it is being
    /// looked at while it is pressed.
    pub fn forget(&self, name: &str) {
        self.shared
            .dismissed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_string());
        let mut directory = self
            .shared
            .directory
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        directory.missing.retain(|node| node.name != name);
    }

    /// The node advertised under `name`, for a caller that needs to talk to
    /// it. `None` once it has gone off the network — which is the ordinary
    /// case between a page rendering a button and somebody pressing it.
    pub fn node(&self, name: &str) -> Option<DiscoveredNode> {
        self.shared
            .found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|node| node.name == name)
            .cloned()
    }

    /// Every node advertised right now, for a caller that needs to talk
    /// to each — the network view reading their `services` (N-12).
    pub fn nodes(&self) -> Vec<DiscoveredNode> {
        self.shared
            .found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Builds a directory that says exactly `nodes` are out there, with no
    /// browsing thread behind it — for a test that needs to drive a
    /// consumer of this type (`connections.rs`'s routing worker) against a
    /// discovery list it controls, rather than a real network.
    #[cfg(test)]
    pub(crate) fn for_test(nodes: Vec<(DiscoveredNode, bool)>) -> NodeDirectory {
        let shared = Arc::new(Shared::default());
        NodeDirectory::apply_test_nodes(&shared, nodes);
        NodeDirectory {
            shared,
            thread: None,
        }
    }

    /// Changes what a test directory reports discovery as knowing about —
    /// for a test that needs a node to appear, go slow, or disappear
    /// partway through.
    #[cfg(test)]
    pub(crate) fn set_nodes_for_test(&self, nodes: Vec<(DiscoveredNode, bool)>) {
        NodeDirectory::apply_test_nodes(&self.shared, nodes);
    }

    #[cfg(test)]
    fn apply_test_nodes(shared: &Arc<Shared>, nodes: Vec<(DiscoveredNode, bool)>) {
        {
            let mut directory = shared
                .directory
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            directory.supported = true;
            directory.running = true;
            directory.nodes = nodes
                .iter()
                .map(|(node, is_self)| summarise(node, None, is_self.then_some(node.name.as_str())))
                .collect();
        }
        *shared.found.lock().unwrap_or_else(PoisonError::into_inner) =
            nodes.into_iter().map(|(node, _)| node).collect();
    }
}

impl Drop for NodeDirectory {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What one peek at a node found, and when.
#[derive(Debug, Clone)]
struct Peek {
    at: Instant,
    /// The node's change count when this was read, so an advertisement
    /// that moved is re-read and one that did not is left alone.
    changes: u64,
    reachable: bool,
    senders: Option<usize>,
    receivers: Option<usize>,
    note: String,
}

/// What this session knows about one node it has seen, whether or not the
/// network is still advertising it.
#[derive(Debug, Clone)]
struct Remembered {
    /// The host the node resolved to, and the address it resolved *to*
    /// where one could be had.
    ///
    /// Both are kept because they fail at different times. A `.local.`
    /// name stops resolving when a box's mDNS responder goes down, which
    /// is often the same moment its service stops being advertised — and
    /// the fault R-25 was written for is a box whose responder is fine and
    /// whose control software is not, still perfectly answerable at the
    /// address it had. Looking one up while the node is healthy means the
    /// probe still has somewhere to go when the name is gone.
    host: String,
    address: Option<String>,
    /// The API root to ask when looking at this node — its own versioned
    /// one where it said which version it speaks.
    ///
    /// The unversioned base is what you ask a node you know nothing about,
    /// and a node we have talked to is not one of those. Every peek at the
    /// bench converter since M2-08 has gone through a versioned path, so
    /// that is the path with hardware behind it; asking the base and
    /// getting a 404 from a device that simply does not serve it would
    /// report a sick node as "something else took the port".
    api_root: String,
    /// When the address was last looked up. A lookup that fails can block
    /// for seconds, and this is the thread the rest of the list is read
    /// on, so a name that would not resolve is retried on the slow timer
    /// rather than every tick.
    last_resolve: Instant,
    port: u16,
    /// What it last was, in the words the list used: "9 outputs, 9 inputs".
    was: String,
    last_seen: Instant,
    /// `None` while the network is still advertising it.
    gone: Option<Gone>,
}

/// A remembered node that has stopped being advertised, and what has been
/// found out about it since.
#[derive(Debug, Clone)]
struct Gone {
    /// What the last look found. `None` before the first one.
    condition: Option<NodeCondition>,
    /// When the next look is due, and the gap after that one.
    next_look: Instant,
    backoff: Duration,
}

impl Remembered {
    fn new(node: &DiscoveredNode, now: Instant) -> Remembered {
        Remembered {
            host: node.host_name().to_string(),
            address: resolve(node.host_name(), node.port),
            api_root: api_root(node),
            last_resolve: now,
            port: node.port,
            was: "seen on this network".to_string(),
            last_seen: now,
            gone: None,
        }
    }

    /// Folds in a node that is on the network right now. A node being
    /// advertised is a node that is not missing, whatever was found about
    /// it while it was.
    fn seen(&mut self, node: &DiscoveredNode, peek: Option<&Peek>, now: Instant) {
        if self.host != node.host_name() || self.port != node.port {
            self.host = node.host_name().to_string();
            self.port = node.port;
            self.address = resolve(&self.host, self.port);
            self.last_resolve = now;
        } else if self.address.is_none()
            && now.saturating_duration_since(self.last_resolve) >= SLOW_POLL
        {
            // It may not have been resolvable the first time we looked —
            // an interface that had just come up, say. Worth another go
            // while the node is here to answer, but on the slow timer: a
            // name with nothing behind it takes the resolver seconds to
            // give up on, and doing that every half-second would stall
            // every other node's peek behind it.
            self.address = resolve(&self.host, self.port);
            self.last_resolve = now;
        }
        // Only an answer counts as "what it was". A peek that failed
        // carries an error sentence, which is not a description of the
        // node and would read very strangely as one.
        if let Some(peek) = peek {
            if peek.reachable {
                self.was = peek.note.clone();
            }
        }
        self.api_root = api_root(node);
        self.last_seen = now;
        self.gone = None;
    }

    /// Notices that the network has stopped advertising it. The first look
    /// is due immediately: this is the moment an operator is most likely
    /// to be watching the tab and wondering where their converter went.
    fn went_quiet(&mut self, now: Instant) {
        if self.gone.is_none() {
            self.gone = Some(Gone {
                condition: None,
                next_look: now,
                backoff: PROBE_BACKOFF_FIRST,
            });
        }
    }

    /// Where a look at this node should go: the address it resolved to
    /// while it was healthy, or the name if that is all there ever was.
    fn probe_host(&self) -> &str {
        self.address.as_deref().unwrap_or(&self.host)
    }

    /// `10.0.0.2:8090` — what the sentence about this node names.
    fn endpoint(&self) -> String {
        format!("{}:{}", self.probe_host(), self.port)
    }
}

/// The address a name stands for, looked up while there is still something
/// there to answer.
///
/// Blocking, and deliberately done at most once or twice per node per
/// session rather than per look: for a `.local.` name it is an mDNS query,
/// which is cheap on-link and pointless to repeat.
fn resolve(host: &str, port: u16) -> Option<String> {
    (host, port)
        .to_socket_addrs()
        .ok()?
        .next()
        .map(|address| address.ip().to_string())
}

/// Drops everything the operator has dismissed.
///
/// This is what makes "forget this node" mean it: a name in `dismissed` is
/// not remembered, so it is never due for a look and never drawn. If the
/// network advertises it again it is remembered afresh — a box that has
/// actually come back is not one anybody is being nagged about.
fn forget_dismissed(remembered: &mut HashMap<String, Remembered>, dismissed: &HashSet<String>) {
    if dismissed.is_empty() {
        return;
    }
    remembered.retain(|name, _| !dismissed.contains(name));
}

/// Drops a remembered node once it has been gone long enough that
/// remembering it is noise rather than help (R-27, [`MISSING_FORGET_AFTER`]).
///
/// A node the network is still advertising is never touched here, however
/// long ago it was first seen — `gone` is only set once it stops being
/// advertised, so this is entirely about the missing list, never the live
/// one.
fn forget_stale(remembered: &mut HashMap<String, Remembered>, now: Instant) {
    remembered.retain(|_, entry| match &entry.gone {
        None => true,
        Some(_) => now.saturating_duration_since(entry.last_seen) < MISSING_FORGET_AFTER,
    });
}

/// Marks everything remembered but not currently advertised as gone quiet.
///
/// Only when the browse is actually running. A browse that fails is
/// restarted rather than abandoned, and while that is happening
/// [`lunalux_nmos::NodeBrowser::browsing`] goes false while the published
/// list stays exactly as it was — R-27; it used to be emptied, which is
/// the behaviour this guard was originally written against (R-24).
/// Either way the list has stopped being updated, and reading a list that
/// is merely not moving as "every box on the bench went away at once"
/// would fill the page with alarming rows about a fault that is ours, at
/// exactly the moment an operator is already wondering what happened —
/// which is the failure mode this whole task is about, pointed the other
/// way.
fn note_who_is_missing(
    remembered: &mut HashMap<String, Remembered>,
    nodes: &[DiscoveredNode],
    running: bool,
    now: Instant,
) {
    if !running {
        return;
    }
    for (name, entry) in remembered.iter_mut() {
        if !nodes.iter().any(|node| &node.name == name) {
            entry.went_quiet(now);
        }
    }
}

/// Which remembered node, if any, is due to be looked at now.
///
/// At most one, however many have gone quiet: each look costs up to
/// [`PROBE_TIMEOUT`] of this thread, and a bench where four boxes went
/// down with a power strip must not spend six seconds of every tick
/// finding that out. The one whose look is furthest overdue goes first, so
/// none of them starves.
fn due_for_a_look(remembered: &HashMap<String, Remembered>, now: Instant) -> Option<String> {
    remembered
        .iter()
        .filter_map(|(name, entry)| {
            let gone = entry.gone.as_ref()?;
            (now >= gone.next_look).then(|| (gone.next_look, name.clone()))
        })
        .min()
        .map(|(_, name)| name)
}

/// Writes down what a look found and schedules the next one, twice as far
/// off as the last gap and never further than [`PROBE_BACKOFF_MAX`].
fn record_look(gone: &mut Gone, condition: NodeCondition, now: Instant) {
    gone.condition = Some(condition);
    gone.next_look = now + gone.backoff;
    gone.backoff = (gone.backoff * 2).min(PROBE_BACKOFF_MAX);
}

/// Goes and asks one node that has stopped advertising itself what it has
/// to say for itself. One request, no retries — see `lunalux_nmos::health`.
fn look_at(entry: &Remembered) -> NodeCondition {
    health::look(
        &TcpTransport::new(entry.probe_host(), entry.port, PROBE_TIMEOUT),
        &entry.api_root,
    )
}

/// The path to ask this node about itself: its own versioned API root,
/// or the unversioned base when it offers no version we speak.
fn api_root(node: &DiscoveredNode) -> String {
    match node.api_version() {
        Some(version) => format!("{}{version}/", health::NODE_API_ROOT),
        None => health::NODE_API_ROOT.to_string(),
    }
}

/// One remembered node as the page shows it.
fn missing_summary(name: &str, entry: &Remembered, now: Instant) -> MissingNode {
    let endpoint = entry.endpoint();
    let (note, advice, kind) = match entry.gone.as_ref().and_then(|gone| gone.condition.as_ref()) {
        Some(condition) => (
            condition.say(Some(name), &endpoint),
            condition.what_to_do(Some(name), &endpoint),
            condition.kind().to_string(),
        ),
        // Between a node dropping off the network and the first look
        // finishing. Says what is known — it was here, it is not being
        // advertised now — and does not guess at the rest.
        None => (
            format!("{name} has stopped announcing itself. Asking it directly."),
            String::new(),
            String::new(),
        ),
    };
    MissingNode {
        name: name.to_string(),
        endpoint,
        was: entry.was.clone(),
        last_seen_seconds_ago: now.saturating_duration_since(entry.last_seen).as_secs(),
        note,
        advice,
        detail: entry
            .gone
            .as_ref()
            .and_then(|gone| gone.condition.as_ref())
            .map(NodeCondition::detail)
            .unwrap_or_default(),
        kind,
    }
}

fn run(shared: &Arc<Shared>, interface: InterfaceIndex, advertisement: Option<&Advertisement>) {
    let mut browser: Option<NodeBrowser> = None;
    let mut next_start = Instant::now();
    let mut peeks: HashMap<String, Peek> = HashMap::new();
    // Kept across browser restarts, unlike `peeks`: what this session has
    // seen is exactly the knowledge R-25 needs, and a browse restarting is
    // not a reason to forget that a converter was here five minutes ago.
    let mut remembered: HashMap<String, Remembered> = HashMap::new();
    let mut seen_generation = u64::MAX;
    let mut was_running = false;

    while !shared.stop.load(Ordering::Acquire) {
        // R-24: starting the browse used to be a one-shot, so an mDNS
        // daemon that was not there at launch — or an interface in the
        // middle of coming up — cost this process every NMOS feature
        // until it was restarted.
        if browser.is_none() && Instant::now() >= next_start {
            match NodeBrowser::start(interface) {
                Ok(started) => {
                    browser = Some(started);
                    // Everything is news to a browse that has just begun.
                    seen_generation = u64::MAX;
                    peeks.clear();
                }
                Err(error) => {
                    // A build with no DNS-SD linked will never succeed, and
                    // retrying it every five seconds forever would be a
                    // thread spinning on a decision made at compile time.
                    // `NodeDirectory::start` has already put that in the
                    // operator's words, so leave its message standing.
                    if matches!(error, DnsSdError::Unsupported(_)) {
                        return;
                    }
                    // A daemon with no local-only mode is the same kind of
                    // settled answer — it is this machine's Avahi and an
                    // NMOS link on loopback, and neither changes on a
                    // timer. It says so in its own words, which is why it
                    // is published rather than left to `start`'s message.
                    if matches!(error, DnsSdError::NoLocalOnly(_)) {
                        not_looking(shared, &error);
                        return;
                    }
                    not_looking(shared, &error);
                    next_start = Instant::now() + BROWSER_RESTART;
                }
            }
        }
        let Some(browser) = browser.as_ref() else {
            was_running = false;
            std::thread::sleep(TICK);
            continue;
        };

        let generation = browser.generation();
        let nodes = browser.nodes();
        let running = browser.browsing();
        // Whether LunaLux is looking is as much a change to publish as a
        // node arriving: it is what the page reads to tell an empty list
        // apart from a stopped search.
        let network_moved = generation != seen_generation || running != was_running;
        seen_generation = generation;
        was_running = running;

        // Nodes that have gone away take their last answer with them.
        peeks.retain(|name, _| nodes.iter().any(|node| &node.name == name));

        let mut refreshed = false;
        for node in &nodes {
            if !needs_peek(peeks.get(&node.name), node, network_moved) {
                continue;
            }
            peeks.insert(node.name.clone(), peek(node));
            refreshed = true;
            // Published as each one is read: a bench with an unplugged
            // device on it still shows the rest without waiting.
            publish(shared, browser, &nodes, &peeks, &remembered, advertisement);
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
        }
        if network_moved && !refreshed {
            publish(shared, browser, &nodes, &peeks, &remembered, advertisement);
        }

        // ---------------------------------------------------- R-25
        // Everything above is about what is on the network now. This is
        // about what was, and is not: a node that has been seen and then
        // stops being advertised is a different state from one that was
        // never there, and it is the state that cost an afternoon.
        let now = Instant::now();
        forget_dismissed(
            &mut remembered,
            &shared
                .dismissed
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        forget_stale(&mut remembered, now);
        for node in &nodes {
            remembered
                .entry(node.name.clone())
                .or_insert_with(|| Remembered::new(node, now))
                .seen(node, peeks.get(&node.name), now);
        }
        // Anything advertised again is not dismissed any more: an operator
        // who sent a box away and then plugged it back in wants to see it.
        if !nodes.is_empty() {
            let mut dismissed = shared
                .dismissed
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            dismissed.retain(|name| !nodes.iter().any(|node| &node.name == name));
        }
        note_who_is_missing(&mut remembered, &nodes, running, now);
        // At most one look per tick, and at most one per node per its own
        // backoff — the ceiling R-25 asks to be stated.
        if let Some(name) = due_for_a_look(&remembered, now) {
            if let Some(entry) = remembered.get(&name) {
                let condition = look_at(entry);
                if let Some(gone) = remembered.get_mut(&name).and_then(|e| e.gone.as_mut()) {
                    record_look(gone, condition, Instant::now());
                }
                publish(shared, browser, &nodes, &peeks, &remembered, advertisement);
            }
        } else if !remembered.is_empty() {
            // Ages tick over even when nothing was probed: "last seen 4
            // minutes ago" going stale on the page is its own small lie.
            publish_missing(shared, &remembered, Instant::now());
        }

        std::thread::sleep(TICK);
    }
}

/// Whether a node's lists are worth re-reading now.
fn needs_peek(last: Option<&Peek>, node: &DiscoveredNode, network_moved: bool) -> bool {
    let Some(last) = last else {
        return true;
    };
    // Its advertisement changed — a `ver_*` counter moved, or it moved.
    if network_moved && last.changes != node.changes {
        return true;
    }
    // It could not say. Ask again, slowly.
    if !node.publishes_counters() && last.at.elapsed() >= SLOW_POLL {
        return true;
    }
    // It was not answering when we last tried; a device coming back is
    // worth noticing without waiting for it to change something.
    !last.reachable && last.at.elapsed() >= SLOW_POLL
}

/// Reads one node's sender and receiver lists with the ordinary client.
fn peek(node: &DiscoveredNode) -> Peek {
    let now = Instant::now();
    let client = match node.client_with_timeout(PEEK_TIMEOUT) {
        Ok(client) => client,
        Err(error) => {
            return Peek {
                at: now,
                changes: node.changes,
                reachable: false,
                senders: None,
                receivers: None,
                note: error.what_to_do(),
            }
        }
    };
    match (client.senders(), client.receivers()) {
        (Ok(senders), Ok(receivers)) => Peek {
            at: now,
            changes: node.changes,
            reachable: true,
            senders: Some(senders.len()),
            receivers: Some(receivers.len()),
            note: describe(senders.len(), receivers.len()),
        },
        (Err(error), _) | (_, Err(error)) => Peek {
            at: now,
            changes: node.changes,
            reachable: false,
            senders: None,
            receivers: None,
            note: unhealthy_note(node, &error),
        },
    }
}

/// What to say about a node that is on the network and would not answer.
///
/// A node still advertising itself while every request to it comes back
/// 500 is the same fault as one that has gone quiet and does the same
/// thing — the converter on 2026-08-31 did both — so it gets the same
/// sentence rather than a second vocabulary for one box's bad day
/// (R-25: "for the same reason and in the same words"). Everything else
/// keeps the client's own wording, which is already written for a person.
fn unhealthy_note(node: &DiscoveredNode, error: &NmosError) -> String {
    if let NmosError::Refused { status, detail, .. } = error {
        if (500..600).contains(status) {
            let condition = NodeCondition::ServiceFailing {
                status: *status,
                detail: detail.clone(),
            };
            let endpoint = node.endpoint();
            return format!(
                "{} {}",
                condition.say(Some(&node.name), &endpoint),
                condition.what_to_do(Some(&node.name), &endpoint)
            );
        }
    }
    format!("{error} — {}", error.what_to_do())
}

fn describe(senders: usize, receivers: usize) -> String {
    let plural = |count: usize, one: &str, many: &str| {
        if count == 1 {
            format!("1 {one}")
        } else {
            format!("{count} {many}")
        }
    };
    format!(
        "{}, {}",
        plural(senders, "output", "outputs"),
        plural(receivers, "input", "inputs")
    )
}

fn publish(
    shared: &Arc<Shared>,
    browser: &NodeBrowser,
    nodes: &[DiscoveredNode],
    peeks: &HashMap<String, Peek>,
    remembered: &HashMap<String, Remembered>,
    advertisement: Option<&Advertisement>,
) {
    let ours = advertisement.map(Advertisement::advertised_name);
    let summaries = nodes
        .iter()
        .map(|node| summarise(node, peeks.get(&node.name), ours.as_deref()))
        .collect();
    *shared.found.lock().unwrap_or_else(PoisonError::into_inner) = nodes.to_vec();
    let mut directory = shared
        .directory
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    directory.nodes = summaries;
    directory.missing = missing_summaries(remembered, Instant::now());
    directory.running = browser.browsing();
    directory.message = browser.fault();
}

/// The remembered-node rows on their own, for a tick where nothing about
/// the network itself changed.
fn publish_missing(shared: &Arc<Shared>, remembered: &HashMap<String, Remembered>, now: Instant) {
    let missing = missing_summaries(remembered, now);
    let mut directory = shared
        .directory
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if directory.missing != missing {
        directory.missing = missing;
    }
}

/// Every remembered node the network is not advertising, oldest sighting
/// first so the list does not reshuffle itself under a pointer.
fn missing_summaries(remembered: &HashMap<String, Remembered>, now: Instant) -> Vec<MissingNode> {
    let mut missing: Vec<MissingNode> = remembered
        .iter()
        .filter(|(_, entry)| entry.gone.is_some())
        .map(|(name, entry)| missing_summary(name, entry, now))
        .collect();
    missing.sort_by(|a, b| {
        b.last_seen_seconds_ago
            .cmp(&a.last_seen_seconds_ago)
            .then_with(|| a.name.cmp(&b.name))
    });
    missing
}

/// Says that nothing is being looked for, and why — the state a page has
/// to be able to distinguish from "this network is empty" (R-24).
///
/// **R-27:** this used to clear `directory.nodes` too, which meant a
/// browse that could not (re)start after having run for a while emptied
/// the panel exactly the way a failed read used to in the browser itself.
/// The rows already on screen are not wrong just because the browse is
/// between attempts — leave them, and let `running` say what changed.
fn not_looking(shared: &Arc<Shared>, error: &DnsSdError) {
    let mut directory = shared
        .directory
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    directory.running = false;
    directory.message = Some(format!(
        "LunaLux is not looking for devices on this network: {error} — {}",
        error.what_to_do()
    ));
}

fn summarise(node: &DiscoveredNode, peek: Option<&Peek>, ours: Option<&str>) -> NodeSummary {
    NodeSummary {
        name: node.name.clone(),
        endpoint: node.endpoint(),
        host: node.host_name().to_string(),
        port: node.port,
        api_versions: node.api_versions.iter().map(ToString::to_string).collect(),
        api_version: node.api_version().map(|version| version.to_string()),
        interfaces: node.interface_indices.len(),
        is_self: ours.is_some_and(|ours| ours == node.name),
        reachable: peek.is_some_and(|peek| peek.reachable),
        senders: peek.and_then(|peek| peek.senders),
        receivers: peek.and_then(|peek| peek.receivers),
        publishes_counters: node.publishes_counters(),
        note: match peek {
            Some(peek) => peek.note.clone(),
            None => "found — not asked yet what it has".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos::discovery::ApiVersion;

    fn a_node(name: &str, counters: bool) -> DiscoveredNode {
        DiscoveredNode {
            name: name.to_string(),
            fullname: format!("{name}._nmos-node._tcp.local."),
            host: "converter.local.".into(),
            port: 8090,
            address: None,
            api_versions: vec![ApiVersion::new(1, 2), ApiVersion::new(1, 3)],
            api_proto: "http".into(),
            api_auth: false,
            counters: counters.then(Default::default),
            priority: None,
            interface_indices: vec![21],
            changes: 0,
        }
    }

    fn peeked(changes: u64, reachable: bool, age: Duration) -> Peek {
        Peek {
            at: Instant::now() - age,
            changes,
            reachable,
            senders: Some(9),
            receivers: Some(9),
            note: String::new(),
        }
    }

    #[test]
    fn a_node_nobody_has_asked_about_is_asked() {
        assert!(needs_peek(None, &a_node("box", true), false));
    }

    #[test]
    fn a_node_whose_counters_have_not_moved_is_left_alone() {
        let node = a_node("box", true);
        let last = peeked(node.changes, true, Duration::from_secs(1));
        assert!(!needs_peek(Some(&last), &node, false));
        assert!(
            !needs_peek(Some(&last), &node, true),
            "something else on the network changing is not this node changing"
        );
    }

    #[test]
    fn a_counter_moving_is_what_makes_us_read_a_node_again() {
        let mut node = a_node("box", true);
        let last = peeked(node.changes, true, Duration::from_secs(1));
        node.changes += 1;
        assert!(needs_peek(Some(&last), &node, true));
    }

    /// The fallback the brief asks for: a node that publishes no counters
    /// cannot tell us it changed, so it is polled — slowly.
    #[test]
    fn a_node_with_no_counters_is_polled_slowly_instead() {
        let node = a_node("quiet", false);
        let fresh = peeked(node.changes, true, Duration::from_secs(1));
        assert!(!needs_peek(Some(&fresh), &node, false), "not every tick");

        let stale = peeked(node.changes, true, SLOW_POLL + Duration::from_secs(1));
        assert!(needs_peek(Some(&stale), &node, false));
    }

    #[test]
    fn a_node_that_was_not_answering_is_tried_again_later() {
        let node = a_node("off", true);
        let stale = peeked(node.changes, false, SLOW_POLL + Duration::from_secs(1));
        assert!(needs_peek(Some(&stale), &node, false));
    }

    #[test]
    fn our_own_node_is_marked_as_ours_rather_than_looking_like_a_stranger() {
        let node = a_node("LunaLux (10.9.9.5)", true);
        let mine = summarise(&node, None, Some("LunaLux (10.9.9.5)"));
        assert!(mine.is_self);
        assert!(!summarise(&node, None, Some("LunaLux (10.9.9.6)")).is_self);
        assert!(!summarise(&node, None, None).is_self);
    }

    #[test]
    fn a_summary_says_where_the_node_is_and_what_would_be_spoken_to_it() {
        let summary = summarise(
            &a_node("box", true),
            Some(&peeked(0, true, Duration::ZERO)),
            None,
        );
        assert_eq!(summary.endpoint, "converter.local:8090");
        assert_eq!(summary.api_version.as_deref(), Some("v1.3"));
        assert_eq!(summary.api_versions, vec!["v1.2", "v1.3"]);
        assert_eq!(summary.senders, Some(9));
        assert_eq!(summary.receivers, Some(9));
    }

    // ------------------------------------------------------------- R-25

    /// The acceptance criterion at the level the page renders it: a real
    /// node on a real socket, answering 500, all the way through to the
    /// row an operator reads. Everything between `look_at` and
    /// `missing_summary` is what the directory thread does on a tick.
    ///
    /// Offline by construction — a `TcpListener` on loopback, not the
    /// bench converter, which provides the real case whenever it next
    /// misbehaves.
    #[test]
    fn a_fake_node_answering_500_becomes_the_row_the_page_shows() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = [0u8; 1024];
            let _ = stream.read(&mut seen);
            let _ = stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
        });

        let now = Instant::now();
        let mut entry = Remembered {
            // The name it advertised itself under has stopped resolving,
            // which is the ordinary case: the address kept while it was
            // healthy is what gives the probe somewhere to knock.
            host: "IP-Video-Converter-3x3G.local".into(),
            address: Some("127.0.0.1".into()),
            api_root: "/x-nmos/node/v1.3/".into(),
            last_resolve: now,
            port,
            was: "9 outputs, 9 inputs".into(),
            last_seen: now - Duration::from_secs(120),
            gone: None,
        };
        entry.went_quiet(now);

        let condition = look_at(&entry);
        record_look(entry.gone.as_mut().unwrap(), condition, now);
        server.join().unwrap();

        let row = missing_summary("IP-Video-Converter-3x3G", &entry, now);
        assert_eq!(
            row.kind, "service-failing",
            "a box answering 500 is not a box that has gone: {}",
            row.note
        );
        // What it was, which is what makes the rest worth reading.
        assert_eq!(row.was, "9 outputs, 9 inputs");
        assert_eq!(row.last_seen_seconds_ago, 120);
        // By name, and saying it is answering.
        assert!(row.note.contains("IP-Video-Converter-3x3G"), "{}", row.note);
        assert!(row.note.contains("answering"), "{}", row.note);
        // With the power-cycle suggestion.
        assert!(row.advice.contains("Power-cycle"), "{}", row.advice);
        // And the status where a developer can find it.
        assert!(row.detail.contains("500"), "{}", row.detail);
    }

    fn remembered_node(name: &str, was: &str) -> (String, Remembered) {
        (
            name.to_string(),
            Remembered {
                host: "converter.local".into(),
                address: Some("10.0.0.2".into()),
                api_root: "/x-nmos/node/v1.3/".into(),
                last_resolve: Instant::now(),
                port: 8090,
                was: was.to_string(),
                last_seen: Instant::now(),
                gone: None,
            },
        )
    }

    fn a_bench(entries: Vec<(String, Remembered)>) -> HashMap<String, Remembered> {
        entries.into_iter().collect()
    }

    /// The distinction the whole task turns on: a node still on the
    /// network is not a node to go chasing.
    #[test]
    fn a_node_that_is_still_being_advertised_is_never_looked_at() {
        let bench = a_bench(vec![remembered_node("box", "9 outputs, 9 inputs")]);
        assert_eq!(due_for_a_look(&bench, Instant::now()), None);
        assert!(missing_summaries(&bench, Instant::now()).is_empty());
    }

    /// R-24 meets R-25: a browse that has failed and is restarting empties
    /// the node list. Reading that as "every box went away at once" would
    /// be this task's own failure mode pointed backwards — alarming rows
    /// about a fault that is ours.
    #[test]
    fn a_browse_that_is_restarting_does_not_make_every_node_look_gone() {
        let now = Instant::now();
        let mut bench = a_bench(vec![
            remembered_node("box-a", "9 outputs, 9 inputs"),
            remembered_node("box-b", "1 output, 1 input"),
        ]);

        // The list is empty because LunaLux is not looking, not because
        // the bench emptied.
        note_who_is_missing(&mut bench, &[], false, now);
        assert!(
            missing_summaries(&bench, now).is_empty(),
            "nothing has gone quiet — we stopped listening"
        );
        assert_eq!(due_for_a_look(&bench, now), None);

        // Looking again, and they really are not there.
        note_who_is_missing(&mut bench, &[], true, now);
        assert_eq!(missing_summaries(&bench, now).len(), 2);
    }

    /// And a node that is still in the list is not marked gone just
    /// because another one was.
    #[test]
    fn only_the_nodes_that_actually_left_are_marked_as_having_left() {
        let now = Instant::now();
        let mut bench = a_bench(vec![
            remembered_node("here", "9 outputs, 9 inputs"),
            remembered_node("gone", "1 output, 1 input"),
        ]);
        note_who_is_missing(&mut bench, &[a_node("here", true)], true, now);

        let shown = missing_summaries(&bench, now);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].name, "gone");
    }

    /// A node that stops being advertised is asked at once — this is the
    /// moment the operator is staring at the tab.
    #[test]
    fn a_node_that_goes_quiet_is_asked_straight_away() {
        let now = Instant::now();
        let mut bench = a_bench(vec![remembered_node("box", "9 outputs, 9 inputs")]);
        bench.get_mut("box").unwrap().went_quiet(now);
        assert_eq!(due_for_a_look(&bench, now).as_deref(), Some("box"));
    }

    /// Bounded, as R-25 requires: after a look, the next one is a backoff
    /// away and doubles from there to a ceiling.
    #[test]
    fn looks_back_off_and_stop_getting_rarer_at_the_ceiling() {
        let start = Instant::now();
        let mut entry = remembered_node("box", "9 outputs, 9 inputs").1;
        entry.went_quiet(start);
        let gone = entry.gone.as_mut().unwrap();

        let mut at = start;
        let mut gaps = Vec::new();
        for _ in 0..12 {
            record_look(
                gone,
                NodeCondition::ServiceFailing {
                    status: 500,
                    detail: String::new(),
                },
                at,
            );
            gaps.push(gone.next_look - at);
            at = gone.next_look;
        }

        assert_eq!(gaps[0], PROBE_BACKOFF_FIRST);
        assert_eq!(gaps[1], PROBE_BACKOFF_FIRST * 2);
        assert!(
            gaps.windows(2).all(|pair| pair[1] >= pair[0]),
            "a backoff must never get quicker: {gaps:?}"
        );
        assert_eq!(
            *gaps.last().unwrap(),
            PROBE_BACKOFF_MAX,
            "the gap has to stop growing somewhere, or a box goes unasked for a day"
        );
    }

    /// Whatever has gone down, one tick spends at most one timeout.
    #[test]
    fn only_one_node_is_looked_at_per_cycle_however_many_have_gone() {
        let now = Instant::now();
        let mut bench = a_bench(vec![
            remembered_node("box-a", "9 outputs, 9 inputs"),
            remembered_node("box-b", "1 output, 0 inputs"),
            remembered_node("box-c", "0 outputs, 4 inputs"),
        ]);
        for entry in bench.values_mut() {
            entry.went_quiet(now);
        }
        // Three are due; exactly one is named.
        assert!(due_for_a_look(&bench, now).is_some());
        assert_eq!(
            missing_summaries(&bench, now).len(),
            3,
            "all three are shown"
        );
    }

    /// The overdue one goes first, so nothing starves behind a box that is
    /// backing off slowly.
    #[test]
    fn the_node_waiting_longest_is_the_one_asked() {
        let now = Instant::now();
        let mut bench = a_bench(vec![
            remembered_node("recent", "9 outputs, 9 inputs"),
            remembered_node("overdue", "9 outputs, 9 inputs"),
        ]);
        bench.get_mut("recent").unwrap().went_quiet(now);
        bench.get_mut("overdue").unwrap().went_quiet(now);
        bench
            .get_mut("recent")
            .unwrap()
            .gone
            .as_mut()
            .unwrap()
            .next_look = now - Duration::from_secs(1);
        bench
            .get_mut("overdue")
            .unwrap()
            .gone
            .as_mut()
            .unwrap()
            .next_look = now - Duration::from_secs(60);
        assert_eq!(due_for_a_look(&bench, now).as_deref(), Some("overdue"));
    }

    /// R-27's bound on R-25's memory: a node gone long enough is dropped,
    /// not carried forever.
    #[test]
    fn a_node_gone_longer_than_the_ceiling_is_forgotten() {
        let now = Instant::now();
        let mut bench = a_bench(vec![remembered_node("box", "9 outputs, 9 inputs")]);
        bench.get_mut("box").unwrap().last_seen = now - MISSING_FORGET_AFTER;
        bench.get_mut("box").unwrap().went_quiet(now);

        forget_stale(&mut bench, now);
        assert!(
            bench.is_empty(),
            "gone long enough ago to be noise, not news"
        );
    }

    /// A node still within the ceiling is left alone, whatever backoff it
    /// happens to be on.
    #[test]
    fn a_node_gone_less_than_the_ceiling_is_kept() {
        let now = Instant::now();
        let mut bench = a_bench(vec![remembered_node("box", "9 outputs, 9 inputs")]);
        bench.get_mut("box").unwrap().last_seen =
            now - (MISSING_FORGET_AFTER - Duration::from_secs(1));
        bench.get_mut("box").unwrap().went_quiet(now);

        forget_stale(&mut bench, now);
        assert!(
            bench.contains_key("box"),
            "still within the window a person would call recent"
        );
    }

    /// The ceiling only ever applies to the missing list: a node the
    /// network is still advertising is not touched by it, no matter how
    /// long it has been on the bench.
    #[test]
    fn a_node_still_being_advertised_is_never_forgotten_for_its_age() {
        let now = Instant::now();
        let mut bench = a_bench(vec![remembered_node("box", "9 outputs, 9 inputs")]);
        bench.get_mut("box").unwrap().last_seen = now - MISSING_FORGET_AFTER * 4;

        forget_stale(&mut bench, now);
        assert!(
            bench.contains_key("box"),
            "still here — age alone is not a reason to forget it"
        );
    }

    /// The acceptance criterion: a node that genuinely leaves and is
    /// forgotten stops being probed.
    #[test]
    fn a_node_that_is_forgotten_stops_being_probed_and_stops_being_shown() {
        let now = Instant::now();
        let mut bench = a_bench(vec![
            remembered_node("gone-for-good", "9 outputs, 9 inputs"),
            remembered_node("still-here", "1 output, 1 input"),
        ]);
        for entry in bench.values_mut() {
            entry.went_quiet(now);
        }
        assert_eq!(missing_summaries(&bench, now).len(), 2);

        let dismissed: HashSet<String> = ["gone-for-good".to_string()].into_iter().collect();
        forget_dismissed(&mut bench, &dismissed);

        assert!(!bench.contains_key("gone-for-good"), "it is not remembered");
        assert_eq!(
            due_for_a_look(&bench, now).as_deref(),
            Some("still-here"),
            "the dismissed node is never the one asked"
        );
        let shown = missing_summaries(&bench, now);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].name, "still-here");
    }

    /// A node coming back is a node that is not missing any more, whatever
    /// was found about it while it was.
    #[test]
    fn a_node_that_comes_back_stops_being_reported_as_missing() {
        let now = Instant::now();
        let node = a_node("box", true);
        // Built directly rather than through `Remembered::new`, which
        // resolves a name: these tests must not depend on what this
        // machine's resolver says about `converter.local`.
        let mut entry = remembered_node("box", "9 outputs, 9 inputs").1;
        entry.host = node.host_name().to_string();
        entry.went_quiet(now);
        record_look(
            entry.gone.as_mut().unwrap(),
            NodeCondition::ServiceFailing {
                status: 500,
                detail: String::new(),
            },
            now,
        );
        assert!(entry.gone.is_some());

        entry.seen(
            &node,
            Some(&peeked(0, true, Duration::ZERO)),
            Instant::now(),
        );
        assert!(
            entry.gone.is_none(),
            "it is here — there is nothing to report"
        );
    }

    /// What the operator reads about the box that cost the afternoon: what
    /// it was, what it is doing now, by name, with the power cycle.
    #[test]
    fn a_remembered_node_answering_500_is_a_row_that_says_so() {
        let now = Instant::now();
        let mut entry = remembered_node("IP-Video-Converter-3x3G", "9 outputs, 9 inputs").1;
        entry.last_seen = now - Duration::from_secs(90);
        entry.went_quiet(now);
        record_look(
            entry.gone.as_mut().unwrap(),
            NodeCondition::ServiceFailing {
                status: 500,
                detail: "internal error".into(),
            },
            now,
        );

        let row = missing_summary("IP-Video-Converter-3x3G", &entry, now);
        assert_eq!(row.was, "9 outputs, 9 inputs", "what it last was");
        assert_eq!(row.endpoint, "10.0.0.2:8090", "the address, not the name");
        assert_eq!(row.last_seen_seconds_ago, 90);
        assert_eq!(row.kind, "service-failing");
        assert!(row.note.contains("IP-Video-Converter-3x3G"), "{}", row.note);
        assert!(row.note.contains("10.0.0.2:8090"), "{}", row.note);
        assert!(row.note.contains("answering"), "{}", row.note);
        assert!(row.advice.contains("Power-cycle"), "{}", row.advice);
        assert!(row.detail.contains("500"), "{}", row.detail);
    }

    /// Before the first look has finished, the row says what is known and
    /// does not guess at the rest.
    #[test]
    fn a_node_that_has_only_just_gone_quiet_does_not_pretend_to_know_why() {
        let now = Instant::now();
        let mut entry = remembered_node("box", "9 outputs, 9 inputs").1;
        entry.went_quiet(now);

        let row = missing_summary("box", &entry, now);
        assert!(row.kind.is_empty());
        assert!(row.advice.is_empty(), "no advice until there is a reason");
        assert!(
            row.note.contains("stopped announcing itself"),
            "{}",
            row.note
        );
    }

    /// The probe goes to the address the node resolved to while it was
    /// healthy — a `.local.` name is the first thing to stop working when
    /// a box's mDNS goes down, and the 500 case needs somewhere to knock.
    #[test]
    fn a_look_goes_to_the_address_rather_than_the_name_that_may_have_gone() {
        let entry = remembered_node("box", "9 outputs, 9 inputs").1;
        assert_eq!(entry.probe_host(), "10.0.0.2");
        assert_eq!(entry.endpoint(), "10.0.0.2:8090");

        let mut nameless = entry.clone();
        nameless.address = None;
        assert_eq!(
            nameless.probe_host(),
            "converter.local",
            "with nothing resolved, the name is all there is"
        );
    }

    /// A node we have talked to has already said which version it speaks,
    /// and that versioned path is the one with hardware behind it. Asking
    /// the unversioned base of a device that does not serve it would
    /// report a sick node as an impostor.
    #[test]
    fn a_look_asks_the_version_the_node_said_it_speaks() {
        assert_eq!(api_root(&a_node("box", true)), "/x-nmos/node/v1.3/");

        // Nothing in common: there is no versioned root to ask for, so the
        // base is all that is left.
        let mut stranger = a_node("stranger", true);
        stranger.api_versions = vec![ApiVersion::new(9, 9)];
        assert_eq!(api_root(&stranger), "/x-nmos/node/");
    }

    /// A node still being advertised while every request to it fails is
    /// the same fault, and gets the same sentence.
    #[test]
    fn a_node_that_is_present_and_answering_500_gets_the_same_words() {
        let node = a_node("IP-Video-Converter-3x3G", true);
        let note = unhealthy_note(
            &node,
            &NmosError::Refused {
                status: 500,
                path: "/x-nmos/node/v1.3/senders".into(),
                detail: "internal error".into(),
            },
        );
        assert!(note.contains("IP-Video-Converter-3x3G"), "{note}");
        assert!(note.contains("Power-cycle"), "{note}");

        // Anything else keeps the client's own words, which are already
        // written for a person.
        let other = unhealthy_note(&node, &NmosError::NoVideoSenders);
        assert!(!other.contains("Power-cycle"), "{other}");
    }

    #[test]
    fn what_a_node_has_is_said_in_words_a_person_reads() {
        assert_eq!(describe(9, 9), "9 outputs, 9 inputs");
        assert_eq!(describe(1, 0), "1 output, 0 inputs");
    }
}
