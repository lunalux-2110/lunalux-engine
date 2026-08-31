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

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_nmos::discovery::DiscoveredNode;
use lunalux_nmos::dnssd::DnsSdError;
use lunalux_nmos::{dnssd, NodeBrowser};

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
    pub fn start(advertisement: Option<Arc<Advertisement>>) -> NodeDirectory {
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
                .spawn(move || run(&shared, advertisement.as_deref()))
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

    /// The list as it stands.
    pub fn directory(&self) -> Directory {
        self.shared
            .directory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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

fn run(shared: &Arc<Shared>, advertisement: Option<&Advertisement>) {
    let mut browser: Option<NodeBrowser> = None;
    let mut next_start = Instant::now();
    let mut peeks: HashMap<String, Peek> = HashMap::new();
    let mut seen_generation = u64::MAX;
    let mut was_running = false;

    while !shared.stop.load(Ordering::Acquire) {
        // R-24: starting the browse used to be a one-shot, so an mDNS
        // daemon that was not there at launch — or an interface in the
        // middle of coming up — cost this process every NMOS feature
        // until it was restarted.
        if browser.is_none() && Instant::now() >= next_start {
            match NodeBrowser::start() {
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
            publish(shared, browser, &nodes, &peeks, advertisement);
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
        }
        if network_moved && !refreshed {
            publish(shared, browser, &nodes, &peeks, advertisement);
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
            note: format!("{error} — {}", error.what_to_do()),
        },
    }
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
    directory.running = browser.browsing();
    directory.message = browser.fault();
}

/// Says that nothing is being looked for, and why — the state a page has
/// to be able to distinguish from "this network is empty" (R-24).
fn not_looking(shared: &Arc<Shared>, error: &DnsSdError) {
    let mut directory = shared
        .directory
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    directory.running = false;
    directory.nodes.clear();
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
            api_versions: vec![ApiVersion::new(1, 2), ApiVersion::new(1, 3)],
            api_proto: "http".into(),
            api_auth: false,
            counters: counters.then(Default::default),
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

    #[test]
    fn what_a_node_has_is_said_in_words_a_person_reads() {
        assert_eq!(describe(9, 9), "9 outputs, 9 inputs");
        assert_eq!(describe(1, 0), "1 output, 0 inputs");
    }
}
