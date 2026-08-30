//! Finding NMOS nodes on the network instead of typing their addresses.
//!
//! IS-04 nodes advertise themselves as `_nmos-node._tcp` in `local.`
//! whether or not the network has a registry — which is why a bench needs
//! no registry at all (M6-03). This module browses that service type,
//! resolves each instance to a host and port, reads its TXT record, and
//! hands the result to the client that has talked to real hardware since
//! M2-08.
//!
//! What the bench converter answers, measured rather than assumed:
//!
//! ```text
//! bmd_nmos_10-0-0-2:8090._nmos-node._tcp.local.
//!   can be reached at IP-Video-Converter-3x3G.local.:8090 (interface 21)
//!   txtvers=1 api_auth=false api_proto=http
//!   api_ver=v1.0,v1.1,v1.2,v1.3
//!   ver_dvc=0 ver_flw=0 ver_rcv=0 ver_slf=0 ver_snd=0 ver_src=0
//! ```
//!
//! Three things in there shape this module:
//!
//! - **It resolves to a `.local.` name, not an address**, even though the
//!   instance name has an address embedded in it. The resolution is what
//!   we connect to; the name is a label.
//! - **`api_ver` is a list.** The version to speak is the highest we and
//!   the node have in common ([`DiscoveredNode::api_version`]), never a
//!   compiled-in assumption.
//! - **The `ver_*` counters are the change-detection mechanism.** They
//!   move when a node's resource lists change, so a controller re-reads
//!   one node's API instead of polling every node on the bench
//!   ([`DiscoveredNode::counters`], [`NodeBrowser::generation`]).
//!
//! # One node, however many interfaces
//!
//! The daemon reports an instance once per interface it was seen on — a
//! Mac with Ethernet, Thunderbolt and Wi-Fi on the same network sees the
//! same converter three times. [`NodeBrowser`] keeps one
//! [`DiscoveredNode`] per instance name and remembers which interfaces it
//! arrived on ([`DiscoveredNode::interface_indices`]); it disappears only
//! when the last interface reports it gone.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::client::{NmosClient, DEFAULT_TIMEOUT};
use crate::dnssd::{self, Browse, DnsSdError, Txt, TxtWatch};
use crate::error::NmosError;
use crate::http::TcpTransport;

/// The DNS-SD service type every IS-04 node advertises itself under.
pub const NODE_SERVICE: &str = "_nmos-node._tcp";

/// How long to wait for one instance to resolve to a host and port.
///
/// The answer comes off the local link, so this is not a latency budget
/// but a bound on waiting for a service that went away between being
/// announced and being asked about — the ordinary race when a device is
/// unplugged.
const RESOLVE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long the browse thread waits on the daemon before looking at its
/// stop flag. The daemon pushes changes, so this is only how quickly a
/// browser shuts down, not how quickly a node appears.
const TICK: Duration = Duration::from_millis(250);

/// A version of the IS-04 Node API, as a TXT record spells it: `v1.3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApiVersion {
    pub major: u16,
    pub minor: u16,
}

impl ApiVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Reads `v1.3`. `None` for anything else — a TXT record is a device's
    /// text and may hold whatever it likes.
    pub fn parse(text: &str) -> Option<ApiVersion> {
        let text = text.trim();
        let digits = text.strip_prefix('v').or_else(|| text.strip_prefix('V'))?;
        let (major, minor) = digits.split_once('.')?;
        Some(ApiVersion {
            major: major.parse().ok()?,
            minor: minor.parse().ok()?,
        })
    }
}

impl fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.major, self.minor)
    }
}

/// The Node API versions this client can read, oldest first.
///
/// All four spell the resources this client actually touches the same way
/// — a sender's `id`, `label` and `description`, a receiver's the same,
/// and the IS-05 endpoints it drives are versioned separately — so the
/// honest answer is that we speak any of them and prefer the newest a node
/// offers. The bench converter offers all four and is therefore spoken to
/// in v1.3, which is what M2-08 hardcoded and what this replaces with a
/// choice.
pub const SUPPORTED_API_VERSIONS: &[ApiVersion] = &[
    ApiVersion::new(1, 0),
    ApiVersion::new(1, 1),
    ApiVersion::new(1, 2),
    ApiVersion::new(1, 3),
];

/// The `ver_*` TXT counters, as a node advertises them.
///
/// Eight-bit and wrapping — a watcher compares them against the last
/// values it saw and re-reads the node when one differs. The names are the
/// spec's: `ver_slf` is the node's own resource, `ver_dvc` its devices,
/// and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NodeCounters {
    pub node: u8,
    pub device: u8,
    pub source: u8,
    pub flow: u8,
    pub sender: u8,
    pub receiver: u8,
}

impl NodeCounters {
    /// Reads the counters out of a TXT record, or `None` when the node
    /// advertises none at all — which is a real answer, and the case a
    /// controller has to fall back to a slow poll for.
    pub fn from_txt(txt: &Txt) -> Option<NodeCounters> {
        let read = |key: &str| txt.get(key).and_then(|v| v.trim().parse::<u8>().ok());
        let keys = [
            "ver_slf", "ver_dvc", "ver_src", "ver_flw", "ver_snd", "ver_rcv",
        ];
        if !keys.iter().any(|key| txt.get(key).is_some()) {
            return None;
        }
        Some(NodeCounters {
            node: read("ver_slf").unwrap_or_default(),
            device: read("ver_dvc").unwrap_or_default(),
            source: read("ver_src").unwrap_or_default(),
            flow: read("ver_flw").unwrap_or_default(),
            sender: read("ver_snd").unwrap_or_default(),
            receiver: read("ver_rcv").unwrap_or_default(),
        })
    }
}

/// One NMOS node found on the network, with nothing configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredNode {
    /// The instance name, as the network advertises it —
    /// `bmd_nmos_10-0-0-2:8090`, or whatever an operator called their
    /// LunaLux machine.
    pub name: String,
    /// The full DNS name, `<name>._nmos-node._tcp.local.`.
    pub fullname: String,
    /// What the instance resolved to: usually a `.local.` hostname.
    pub host: String,
    pub port: u16,
    /// The Node API versions the node's TXT record offers.
    pub api_versions: Vec<ApiVersion>,
    /// `http` or `https`, from `api_proto`. Defaults to `http`, which is
    /// what the specification says an absent key means.
    pub api_proto: String,
    /// Whether the node requires authorization (`api_auth`).
    pub api_auth: bool,
    /// The `ver_*` counters, or `None` for a node that publishes none.
    pub counters: Option<NodeCounters>,
    /// Which of this machine's interfaces the node was seen on. More than
    /// one means the same node is reachable two ways, not two nodes.
    pub interface_indices: Vec<u32>,
    /// How many times this node's TXT record has changed since it was
    /// found — the cheap "something over there moved" signal.
    pub changes: u64,
}

impl DiscoveredNode {
    /// The hostname without the trailing dot DNS spells it with, which is
    /// what a socket and a URL want.
    pub fn host_name(&self) -> &str {
        self.host.strip_suffix('.').unwrap_or(&self.host)
    }

    /// `IP-Video-Converter-3x3G.local:8090` — for a message that names an
    /// address, and for a settings field an operator might copy it into.
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host_name(), self.port)
    }

    /// The version to speak to this node: the highest both sides support.
    ///
    /// `None` when the node offers nothing we know, which is a node worth
    /// showing in a list and not worth connecting to.
    pub fn api_version(&self) -> Option<ApiVersion> {
        self.api_versions
            .iter()
            .filter(|offered| SUPPORTED_API_VERSIONS.contains(offered))
            .max()
            .copied()
    }

    /// A client pointed at this node, speaking the version it offers.
    ///
    /// This is the whole point of the module: everything on
    /// [`NmosClient`] — `senders()`, `receivers()`, `patch_receiver()`,
    /// `transport_file()` — is hardware-proven since M2-08 and unchanged.
    /// All that is new is where the address came from.
    pub fn client(&self) -> Result<NmosClient<TcpTransport>, NmosError> {
        self.client_with_timeout(DEFAULT_TIMEOUT)
    }

    /// [`DiscoveredNode::client`] with a different patience — for a
    /// background sweep of several nodes at once, where one that is not
    /// answering must not hold up the rest.
    pub fn client_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<NmosClient<TcpTransport>, NmosError> {
        if !self.api_proto.eq_ignore_ascii_case("http") {
            return Err(NmosError::UnsupportedApiProtocol {
                node: self.name.clone(),
                protocol: self.api_proto.clone(),
            });
        }
        let version = self
            .api_version()
            .ok_or_else(|| NmosError::NoSharedApiVersion {
                node: self.name.clone(),
                offered: version_list(&self.api_versions),
                supported: version_list(SUPPORTED_API_VERSIONS),
            })?;
        Ok(
            NmosClient::with_timeout(self.host_name(), self.port, timeout)
                .speaking_node_api(version),
        )
    }

    /// Whether this node publishes the `ver_*` counters. A node that does
    /// not has to be polled on a timer instead — see
    /// [`NodeBrowser::generation`].
    pub fn publishes_counters(&self) -> bool {
        self.counters.is_some()
    }

    fn from_parts(name: String, resolved: dnssd::Resolved, interface_index: u32) -> DiscoveredNode {
        let mut node = DiscoveredNode {
            name,
            fullname: resolved.fullname,
            host: resolved.host,
            port: resolved.port,
            api_versions: Vec::new(),
            api_proto: "http".to_string(),
            api_auth: false,
            counters: None,
            interface_indices: vec![interface_index],
            changes: 0,
        };
        node.apply_txt(&resolved.txt);
        // The record it arrived with is not a change to it: a node is
        // found at zero, and every count after that is something that
        // moved while we were watching.
        node.changes = 0;
        node
    }

    /// Folds a TXT record in. Returns whether anything a controller cares
    /// about actually moved, so an unchanged re-announcement does not read
    /// as a change.
    fn apply_txt(&mut self, txt: &Txt) -> bool {
        let versions: Vec<ApiVersion> = txt
            .get("api_ver")
            .unwrap_or("v1.0")
            .split(',')
            .filter_map(ApiVersion::parse)
            .collect();
        // An absent api_proto means http (IS-04); an absent api_auth means
        // no authorization required.
        let proto = txt.get("api_proto").unwrap_or("http").trim().to_string();
        let auth = txt
            .get("api_auth")
            .map(|value| value.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let counters = NodeCounters::from_txt(txt);

        let changed = versions != self.api_versions
            || proto != self.api_proto
            || auth != self.api_auth
            || counters != self.counters;
        self.api_versions = versions;
        self.api_proto = proto;
        self.api_auth = auth;
        self.counters = counters;
        if changed {
            self.changes += 1;
        }
        changed
    }
}

fn version_list(versions: &[ApiVersion]) -> String {
    if versions.is_empty() {
        return "nothing this tool recognises".to_string();
    }
    versions
        .iter()
        .map(ApiVersion::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

// ------------------------------------------------------------- the browser

#[derive(Debug, Default)]
struct Shared {
    nodes: Mutex<Vec<DiscoveredNode>>,
    /// Bumped whenever the list or any node's TXT record changes — a
    /// consumer that has seen generation *n* and reads *n* again knows
    /// nothing on the network moved, without asking a single node.
    generation: AtomicU64,
    stop: AtomicBool,
    /// A fault after startup (the daemon going away). Kept rather than
    /// logged so the tool can say why its list stopped updating.
    fault: Mutex<Option<String>>,
}

impl Shared {
    fn publish(&self, nodes: Vec<DiscoveredNode>) {
        *self.nodes.lock().unwrap_or_else(PoisonError::into_inner) = nodes;
        self.generation.fetch_add(1, Ordering::Release);
    }
}

/// A live view of the NMOS nodes on this network.
///
/// Starts one background thread that owns the daemon connection — DNS-SD
/// handles are not thread-safe, so they stay where they were made — and
/// publishes a snapshot every time something changes. Dropping it stops
/// the browse.
#[derive(Debug)]
pub struct NodeBrowser {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl NodeBrowser {
    /// Starts browsing for `_nmos-node._tcp` in `local.`.
    ///
    /// Fails only when the machine has no DNS-SD to browse with; a network
    /// with no nodes on it is an empty list, not an error.
    pub fn start() -> Result<NodeBrowser, DnsSdError> {
        Self::start_service(NODE_SERVICE)
    }

    /// [`NodeBrowser::start`] for a named service type — the seam this
    /// crate's own tests use to browse a type no real device answers, so a
    /// developer's bench (or a CI machine on somebody else's network)
    /// cannot make the tests pass or fail by what is plugged into it.
    pub fn start_service(service_type: &str) -> Result<NodeBrowser, DnsSdError> {
        let shared = Arc::new(Shared::default());
        let (ready, started) = mpsc::channel();
        let service_type = service_type.to_string();
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("nmos-discovery".into())
                .spawn(move || run(&service_type, &shared, &ready))
                .map_err(|e| DnsSdError::Failed {
                    call: "thread::spawn",
                    code: 0,
                    detail: e.to_string(),
                })?
        };
        match started.recv() {
            Ok(Ok(())) => Ok(NodeBrowser {
                shared,
                thread: Some(thread),
            }),
            // The thread reports its own startup failure and then ends.
            Ok(Err(error)) => Err(error),
            Err(_) => Err(DnsSdError::Failed {
                call: "DNSServiceBrowse",
                code: 0,
                detail: "the discovery thread stopped before it started browsing".to_string(),
            }),
        }
    }

    /// Every node found so far, by name.
    pub fn nodes(&self) -> Vec<DiscoveredNode> {
        self.shared
            .nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A number that changes whenever the node list or any node's TXT
    /// record does.
    ///
    /// This is the cheap half of change detection: a consumer keeps the
    /// last generation it acted on, and only re-reads Node APIs when this
    /// differs. Nodes that publish no `ver_*` counters never move it, so a
    /// consumer polls those on a timer as well
    /// ([`DiscoveredNode::publishes_counters`]).
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Why the list stopped updating, if it did.
    pub fn fault(&self) -> Option<String> {
        self.shared
            .fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for NodeBrowser {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One browsed instance and the standing TXT query that watches it.
struct Watched {
    node: DiscoveredNode,
    /// `None` when the daemon would not give us a TXT watch: the node is
    /// still listed and still connectable, it simply has to be polled.
    watch: Option<TxtWatch>,
}

fn run(service_type: &str, shared: &Arc<Shared>, ready: &mpsc::Sender<Result<(), DnsSdError>>) {
    let mut browse = match Browse::start(service_type) {
        Ok(browse) => {
            let _ = ready.send(Ok(()));
            browse
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };

    // Keyed by instance name, which is what identifies a node on the
    // network: the same node seen on three interfaces is one entry with
    // three interface indices.
    let mut watched: BTreeMap<String, Watched> = BTreeMap::new();

    while !shared.stop.load(Ordering::Acquire) {
        let mut fds = vec![browse.fd()];
        let names: Vec<String> = watched.keys().cloned().collect();
        for name in &names {
            match watched.get(name).and_then(|w| w.watch.as_ref()) {
                Some(watch) => fds.push(watch.fd()),
                None => fds.push(-1),
            }
        }

        let ready_fds = match dnssd::wait_readable(&fds, TICK) {
            Ok(ready) => ready,
            Err(error) => {
                fault(
                    shared,
                    format!("waiting on the mDNS daemon failed: {error}"),
                );
                return;
            }
        };
        if shared.stop.load(Ordering::Acquire) {
            return;
        }

        let mut changed = false;

        if ready_fds.first() == Some(&true) {
            match browse.read() {
                Ok(events) => {
                    for event in events {
                        changed |= apply_browse_event(&mut watched, event);
                    }
                }
                Err(error) => {
                    fault(shared, format!("the mDNS browse stopped: {error}"));
                    return;
                }
            }
        }

        for (index, name) in names.iter().enumerate() {
            if ready_fds.get(index + 1) != Some(&true) {
                continue;
            }
            let Some(entry) = watched.get_mut(name) else {
                continue;
            };
            let Some(watch) = entry.watch.as_mut() else {
                continue;
            };
            match watch.read() {
                Ok(updates) => {
                    // Only the last record matters: it is the current one.
                    if let Some(txt) = updates.last() {
                        changed |= entry.node.apply_txt(txt);
                    }
                }
                // One node's TXT watch failing is that node's problem, not
                // the browse's: stop watching it and let it be polled.
                Err(_) => entry.watch = None,
            }
        }

        if changed {
            shared.publish(watched.values().map(|w| w.node.clone()).collect());
        }
    }
}

/// Adds, extends or removes an instance. Returns whether the published
/// list would look different.
fn apply_browse_event(watched: &mut BTreeMap<String, Watched>, event: dnssd::BrowseEvent) -> bool {
    if !event.added {
        let Some(entry) = watched.get_mut(&event.name) else {
            return false;
        };
        entry
            .node
            .interface_indices
            .retain(|index| *index != event.interface_index);
        // Gone from one interface is not gone: a node on a machine's
        // Ethernet *and* Wi-Fi is still there when the Wi-Fi drops.
        if entry.node.interface_indices.is_empty() {
            watched.remove(&event.name);
            return true;
        }
        return true;
    }

    if let Some(entry) = watched.get_mut(&event.name) {
        if entry
            .node
            .interface_indices
            .contains(&event.interface_index)
        {
            return false;
        }
        entry.node.interface_indices.push(event.interface_index);
        entry.node.interface_indices.sort_unstable();
        return true;
    }

    let resolved = match dnssd::resolve(
        &event.name,
        &event.service_type,
        &event.domain,
        event.interface_index,
        RESOLVE_TIMEOUT,
    ) {
        Ok(Some(resolved)) => resolved,
        // Announced and then gone before it could be resolved, or a
        // resolve the daemon refused: either way there is nothing to list.
        Ok(None) | Err(_) => return false,
    };
    let node = DiscoveredNode::from_parts(event.name.clone(), resolved, event.interface_index);
    let watch = TxtWatch::start(&node.fullname).ok();
    watched.insert(event.name, Watched { node, watch });
    true
}

fn fault(shared: &Arc<Shared>, message: String) {
    *shared.fault.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
    shared.generation.fetch_add(1, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txt(pairs: &[(&str, &str)]) -> Txt {
        let mut txt = Txt::new();
        for (key, value) in pairs {
            txt.set(key, value);
        }
        txt
    }

    fn converter() -> DiscoveredNode {
        let mut node = DiscoveredNode {
            name: "bmd_nmos_10-0-0-2:8090".into(),
            fullname: "bmd_nmos_10-0-0-2:8090._nmos-node._tcp.local.".into(),
            host: "IP-Video-Converter-3x3G.local.".into(),
            port: 8090,
            api_versions: Vec::new(),
            api_proto: "http".into(),
            api_auth: false,
            counters: None,
            interface_indices: vec![21],
            changes: 0,
        };
        node.apply_txt(&txt(&[
            ("txtvers", "1"),
            ("api_auth", "false"),
            ("api_proto", "http"),
            ("api_ver", "v1.0,v1.1,v1.2,v1.3"),
            ("ver_dvc", "0"),
            ("ver_snd", "0"),
        ]));
        node
    }

    #[test]
    fn the_version_spoken_is_the_highest_both_sides_offer() {
        assert_eq!(converter().api_version(), Some(ApiVersion::new(1, 3)));
    }

    #[test]
    fn a_node_offering_only_versions_we_do_not_know_is_listed_but_not_connected_to() {
        let mut node = converter();
        node.apply_txt(&txt(&[("api_ver", "v2.0,v2.1")]));
        assert_eq!(node.api_version(), None);
        let error = node.client().expect_err("nothing in common to speak");
        assert!(
            error.to_string().contains("v2.0"),
            "the message should say what the node offered: {error}"
        );
    }

    #[test]
    fn a_node_serving_https_is_refused_rather_than_talked_to_in_the_clear() {
        let mut node = converter();
        node.apply_txt(&txt(&[("api_ver", "v1.3"), ("api_proto", "https")]));
        let error = node.client().expect_err("this client has no TLS");
        assert!(matches!(error, NmosError::UnsupportedApiProtocol { .. }));
    }

    #[test]
    fn the_address_to_connect_to_is_the_resolved_host_not_the_instance_name() {
        // The converter's instance name has an address in it. The
        // resolution is the authoritative half, and the trailing dot goes.
        assert_eq!(converter().endpoint(), "IP-Video-Converter-3x3G.local:8090");
    }

    #[test]
    fn a_txt_record_with_no_counters_says_so_rather_than_reading_as_all_zero() {
        let mut node = converter();
        node.apply_txt(&txt(&[("api_ver", "v1.3")]));
        assert!(!node.publishes_counters());
        assert_eq!(node.counters, None);
    }

    #[test]
    fn a_counter_moving_counts_as_a_change_and_an_identical_record_does_not() {
        let mut node = converter();
        let before = node.changes;

        let same = txt(&[
            ("api_ver", "v1.0,v1.1,v1.2,v1.3"),
            ("api_proto", "http"),
            ("api_auth", "false"),
            ("ver_dvc", "0"),
            ("ver_snd", "0"),
        ]);
        assert!(!node.apply_txt(&same), "nothing moved");
        assert_eq!(node.changes, before);

        let mut moved = same.clone();
        moved.set("ver_snd", "1");
        assert!(node.apply_txt(&moved), "the sender list changed");
        assert_eq!(node.changes, before + 1);
        assert_eq!(node.counters.unwrap().sender, 1);
    }

    #[test]
    fn versions_are_read_from_the_record_rather_than_assumed() {
        assert_eq!(ApiVersion::parse("v1.3"), Some(ApiVersion::new(1, 3)));
        assert_eq!(ApiVersion::parse(" v1.10 "), Some(ApiVersion::new(1, 10)));
        assert_eq!(ApiVersion::parse("1.3"), None);
        assert_eq!(ApiVersion::parse("banana"), None);
        assert_eq!(ApiVersion::new(1, 10).to_string(), "v1.10");
    }

    #[test]
    fn a_node_seen_on_three_interfaces_is_one_node_until_the_last_one_goes() {
        let mut watched = BTreeMap::new();
        let name = "fake-node".to_string();
        // Built by hand rather than through a browse event, because
        // resolving needs a daemon and this is about the bookkeeping.
        watched.insert(
            name.clone(),
            Watched {
                node: DiscoveredNode {
                    interface_indices: vec![4],
                    ..converter()
                },
                watch: None,
            },
        );
        let event = |added, index| dnssd::BrowseEvent {
            added,
            interface_index: index,
            name: name.clone(),
            service_type: "_nmos-node._tcp.".into(),
            domain: "local.".into(),
        };

        apply_browse_event(&mut watched, event(true, 11));
        apply_browse_event(&mut watched, event(true, 15));
        assert_eq!(watched.len(), 1, "one node, three interfaces");
        assert_eq!(watched[&name].node.interface_indices, vec![4, 11, 15]);

        // A second announcement on an interface already known changes
        // nothing at all.
        assert!(!apply_browse_event(&mut watched, event(true, 11)));

        apply_browse_event(&mut watched, event(false, 11));
        apply_browse_event(&mut watched, event(false, 15));
        assert_eq!(watched.len(), 1, "still reachable on interface 4");

        assert!(apply_browse_event(&mut watched, event(false, 4)));
        assert!(watched.is_empty(), "the last interface reported it gone");
    }
}
