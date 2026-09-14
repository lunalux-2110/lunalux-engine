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
//!   we connect to; the name is a label. **A name is what we show, not
//!   what we dial (R-26).** `dnssd::resolve_address` turns that name into
//!   an address on the same interface the browse itself is pinned to —
//!   never the system resolver's unscoped answer, which can hand back an
//!   address this machine no longer has on another interface. Two Macs
//!   whose Thunderbolt bridge had gone down still discovered each other
//!   over Wi-Fi and could not be patched, failing with *"cannot reach the
//!   video device at prawnstar.local:7811"* — a stale address the name
//!   resolved to, not the one the browse had just answered on
//!   ([`DiscoveredNode::address`]).
//! - **`api_ver` is a list.** The version to speak is the highest we and
//!   the node have in common ([`DiscoveredNode::api_version`]), never a
//!   compiled-in assumption.
//! - **The `ver_*` counters are the change-detection mechanism.** They
//!   move when a node's resource lists change, so a controller re-reads
//!   one node's API instead of polling every node on the bench
//!   ([`DiscoveredNode::counters`], [`NodeBrowser::generation`]).
//!
//! # One network, chosen (ADR 0020, R-30)
//!
//! A browse happens on **one interface**: the same one this machine's own
//! node is advertised on, which is the NMOS link an operator picked in
//! Settings. Browsing narrows with advertising because a node on a network
//! we do not advertise on is a node we cannot route video to anyway — and
//! because browsing everything is how R-26's two Macs found each other
//! perfectly over Wi-Fi while nothing could be routed, leaving the panel
//! offering a Patch button for a path video could never take.
//!
//! The daemon still reports an instance once per interface it was seen on,
//! so the de-duplication below stays: a node reachable twice over one
//! browsed interface is one node. [`NodeBrowser`] keeps one
//! [`DiscoveredNode`] per instance name and remembers which interfaces it
//! arrived on ([`DiscoveredNode::interface_indices`]); it disappears only
//! when the last interface reports it gone.
//!
//! # Surviving an interface that goes away and comes back (R-24)
//!
//! *"i replugged the thunderbolt ethernet adapter... after replugging i
//! only see my lunalux source and dest in NMOS, none of the blackmagic
//! stuff shows up."*
//!
//! The browse itself is not the problem: the daemon owns the machine's
//! multicast socket and outlives any one interface, so it re-announces
//! every instance when a NIC returns, with no help from us. (R-30 pinned
//! the browse to one interface index, and that is a *kernel* index, not a
//! name: an adapter that comes back as a different index is a browse
//! pointing at nothing. Resolving the name happens once at startup, and
//! restarting LunaLux Bench is what moves it — see R-26's renumbering
//! finding and R-30's SESSION-NOTES.) **The announcement
//! that used to be dropped is the one arriving in the same second as the
//! interface.** A new instance is resolved inline, and a resolve that
//! timed out (1.5 s, [`RESOLVE_TIMEOUT`]) or that the daemon refused
//! simply returned "nothing to list" — the browse Add event was consumed
//! and never repeated, so the node stayed invisible until Bench was
//! restarted. Which is exactly what an interface coming back looks like:
//! the service is announced the instant the link is up, and its address
//! record is not answerable yet.
//!
//! So an announcement that will not resolve is *kept* and retried on a
//! backoff ([`RESOLVE_RETRY`] doubling to [`RESOLVE_RETRY_MAX`]) until it
//! resolves or the daemon says the instance has gone. And, as the belt to
//! that brace, a browse that fails after startup no longer ends the thread
//! — [`NodeBrowser::browsing`] goes false so a page can say so, and the
//! browse is started again.
//!
//! # A restarting browse must not empty the screen (R-27)
//!
//! *"usually I have just enough time to select the source and destination
//! but before I can click patch it vanishes from the screen."*
//!
//! The fix above used to stop there, and left one thing exactly as
//! flinching as the interface-loss fault it was written to survive: on a
//! failed `read()` it cleared `watched`, published an empty list, and only
//! then started the browse again. A TXT watch failing one branch below was
//! already handled as "that node's problem, not the browse's" — a browse
//! read failing got the harsher answer for no better reason. The daemon
//! replays every instance it knows to a new browse (that is what makes the
//! interface-loss fix above work at all), so a failed read has nothing to
//! reconcile: [`browse_read_failed`] marks the browse not running and
//! records the fault, and leaves `watched` — and everything published from
//! it — exactly where it was. The list a page shows during
//! [`BROWSE_RESTART`] is the same list it showed a moment before, not a
//! blank one that fills back in.

use std::collections::BTreeMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::client::{NmosClient, DEFAULT_TIMEOUT};
use crate::dnssd::{self, Browse, DnsSdError, InterfaceIndex, Txt, TxtWatch};
use crate::error::NmosError;
use crate::http::TcpTransport;

/// The DNS-SD service type every IS-04 node advertises itself under.
pub const NODE_SERVICE: &str = "_nmos-node._tcp";

/// The DNS-SD service type an IS-04 **Registration API** advertises itself
/// under — what a node browses to find a registry to join (ADR 0021).
///
/// The same browse machinery as [`NODE_SERVICE`]: a registry is one more
/// thing announcing itself in `local.` with an `api_ver` list and an
/// `api_proto`, plus the `pri` this module reads into
/// [`DiscoveredNode::priority`]. It is browsed on the NMOS link and
/// nowhere else, for exactly the reasons the module docs give above —
/// registering this machine onto a network nobody nominated is the same
/// leak as advertising onto one.
pub const REGISTRATION_SERVICE: &str = "_nmos-registration._tcp";

/// The *other* service type the same Registration API is advertised
/// under, and the one IS-04 v1.3 specifies.
///
/// **RFC 6763 caps a DNS-SD service name at 15 characters, and
/// `nmos-registration` is 17.** IS-04 renamed it at v1.3 for exactly that
/// reason, so a registry advertises the long spelling for controllers
/// speaking v1.0–v1.2 and the short one for v1.3 — the AMWA reference
/// registry publishes *both*, which is how N-04 found this at the bench
/// rather than in the specification.
///
/// A node that browsed only [`REGISTRATION_SERVICE`] would be invisible to
/// a v1.3-only registry, which is precisely the corner ADR 0021 exists to
/// keep us out of, so [`crate::registration::RegistryBrowser`] browses
/// both and treats one registry answering to two names as one registry.
///
/// (macOS's `mDNSResponder` accepts the over-long spelling in practice —
/// measured, both registering and browsing — so this is about what a
/// *registry* chooses to advertise, not about what this machine can ask
/// for.)
pub const REGISTER_SERVICE: &str = "_nmos-register._tcp";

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

/// How long before an announcement that could not be resolved is tried
/// again, and the ceiling that retry doubles up to.
///
/// The first retry is quick because the case it exists for is quick: an
/// interface has just come back and its address record is a moment behind
/// its service announcement. The ceiling is what keeps a device that
/// announces itself and then never answers — a machine half-asleep, a
/// firewall — from costing a resolve attempt every second for as long as
/// Bench runs.
const RESOLVE_RETRY: Duration = Duration::from_secs(1);
const RESOLVE_RETRY_MAX: Duration = Duration::from_secs(30);

/// How long to wait for the address behind a name that has just resolved
/// (R-26).
///
/// Shorter than [`RESOLVE_TIMEOUT`] on purpose: this is a second question
/// about a node that has just answered the first one, over the same
/// interface, so the daemon almost always has the record already. A node
/// stays connectable by name while this is pending or never lands
/// ([`DiscoveredNode::client`]), so there is nothing to be gained by
/// making a browse wait as long for it as it does for the first answer.
const ADDRESS_TIMEOUT: Duration = Duration::from_millis(750);

/// How long after the browse itself fails before it is started again.
const BROWSE_RESTART: Duration = Duration::from_secs(2);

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
    /// The address `host` resolves to on the interface this node was found
    /// on, or `None` when that lookup has not answered (yet, or ever —
    /// [`DiscoveredNode::client`] falls back to connecting by name).
    pub address: Option<Ipv4Addr>,
    /// The Node API versions the node's TXT record offers.
    pub api_versions: Vec<ApiVersion>,
    /// `http` or `https`, from `api_proto`. Defaults to `http`, which is
    /// what the specification says an absent key means.
    pub api_proto: String,
    /// Whether the node requires authorization (`api_auth`).
    pub api_auth: bool,
    /// The `ver_*` counters, or `None` for a node that publishes none.
    pub counters: Option<NodeCounters>,
    /// The advertised priority (`pri`), **lower being preferred**, or
    /// `None` when the instance publishes none.
    ///
    /// This is how IS-04 orders several registries for high availability
    /// (ADR 0021 §4): a node joins the lowest-numbered reachable one and
    /// fails over to the next when it goes away. Values of 100 and above
    /// mark a passive backup that is not to be used while any active
    /// registry is reachable. `_nmos-node._tcp` advertisements do not
    /// carry it, so it is `None` for an ordinary node and meaningful only
    /// on a [`REGISTRATION_SERVICE`] browse.
    pub priority: Option<u32>,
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
        // The address, when the interface-scoped lookup found one — never
        // the `.local.` name handed to the system resolver, which answers
        // from every interface it knows about and can hand back one this
        // machine no longer has (R-26, this module's docs). Falling back
        // to the name when there is no address keeps a node still
        // connectable while that lookup is pending or has never landed,
        // rather than making every node undialable until it does.
        let host = self
            .address
            .map(|addr| addr.to_string())
            .unwrap_or_else(|| self.host_name().to_string());
        Ok(NmosClient::with_timeout(host, self.port, timeout).speaking_node_api(version))
    }

    /// Whether this node publishes the `ver_*` counters. A node that does
    /// not has to be polled on a timer instead — see
    /// [`NodeBrowser::generation`].
    pub fn publishes_counters(&self) -> bool {
        self.counters.is_some()
    }

    fn from_parts(
        name: String,
        resolved: dnssd::Resolved,
        address: Option<Ipv4Addr>,
        interface_index: u32,
    ) -> DiscoveredNode {
        let mut node = DiscoveredNode {
            name,
            fullname: resolved.fullname,
            host: resolved.host,
            port: resolved.port,
            address,
            api_versions: Vec::new(),
            api_proto: "http".to_string(),
            api_auth: false,
            counters: None,
            priority: None,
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
        // A registry that stops advertising `pri`, or changes it, has
        // changed where it sits in the failover order — which is a change
        // a consumer has to see, so it counts like any other.
        let priority = txt.get("pri").and_then(|v| v.trim().parse::<u32>().ok());

        let changed = versions != self.api_versions
            || proto != self.api_proto
            || auth != self.api_auth
            || counters != self.counters
            || priority != self.priority;
        self.api_versions = versions;
        self.api_proto = proto;
        self.api_auth = auth;
        self.counters = counters;
        self.priority = priority;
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
    /// Whether the browse is running right now.
    ///
    /// False between a browse failing and the next one starting. A page
    /// needs this to tell "there is nothing on this network" apart from
    /// "LunaLux is not looking at the moment", which an empty list alone
    /// cannot say (R-24).
    browsing: AtomicBool,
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
    /// Starts browsing for `_nmos-node._tcp` in `local.` on one interface.
    ///
    /// `interface` is the NMOS link — the same one this machine advertises
    /// its own node on (ADR 0020). There is no "look everywhere" form, and
    /// that is the point: see this module's docs.
    ///
    /// Fails only when the machine has no DNS-SD to browse with; a network
    /// with no nodes on it is an empty list, not an error.
    pub fn start(interface: InterfaceIndex) -> Result<NodeBrowser, DnsSdError> {
        Self::start_service(NODE_SERVICE, interface)
    }

    /// [`NodeBrowser::start`] for a named service type.
    ///
    /// Two callers: [`REGISTRATION_SERVICE`], which is how
    /// [`crate::registration::RegistryBrowser`] finds registries over the
    /// same machinery rather than a second one; and this crate's own
    /// tests, which browse a type no real device answers so that a
    /// developer's bench (or a CI machine on somebody else's network)
    /// cannot make them pass or fail by what is plugged into it.
    pub fn start_service(
        service_type: &str,
        interface: InterfaceIndex,
    ) -> Result<NodeBrowser, DnsSdError> {
        let shared = Arc::new(Shared::default());
        let (ready, started) = mpsc::channel();
        let service_type = service_type.to_string();
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("nmos-discovery".into())
                .spawn(move || run(&service_type, interface, &shared, &ready))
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

    /// Whether the browse is running right now.
    ///
    /// An empty [`NodeBrowser::nodes`] means two very different things
    /// depending on this: nothing is on the network, or nothing is
    /// looking. A browse that fails is restarted rather than abandoned
    /// (R-24), so `false` is normally a second or two rather than for
    /// good — but it is a second or two a page should be honest about.
    pub fn browsing(&self) -> bool {
        self.shared.browsing.load(Ordering::Acquire)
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

fn run(
    service_type: &str,
    interface: InterfaceIndex,
    shared: &Arc<Shared>,
    ready: &mpsc::Sender<Result<(), DnsSdError>>,
) {
    // Startup is still all-or-nothing, and reported to the caller: a
    // machine with no DNS-SD at all should say so rather than retry
    // forever in the background. Everything after startup is recoverable.
    let mut browse = match Browse::start(service_type, interface) {
        Ok(browse) => {
            let _ = ready.send(Ok(()));
            shared.browsing.store(true, Ordering::Release);
            Some(browse)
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
    // Announcements that have not resolved yet — the ones an interface
    // coming back produces (R-24).
    let mut pending: Vec<Pending> = Vec::new();
    let mut restart_at = Instant::now();

    while !shared.stop.load(Ordering::Acquire) {
        if browse.is_none() && Instant::now() >= restart_at {
            match Browse::start(service_type, interface) {
                Ok(started) => {
                    // The daemon replays every instance it knows to a new
                    // browse, so there is nothing to carry across and
                    // nothing to ask for.
                    browse = Some(started);
                    shared.browsing.store(true, Ordering::Release);
                    clear_fault(shared);
                }
                Err(error) => {
                    fault(
                        shared,
                        format!(
                            "LunaLux is not looking for devices on this network: {error} — {}",
                            error.what_to_do()
                        ),
                    );
                    restart_at = Instant::now() + BROWSE_RESTART;
                }
            }
        }

        // `-1` while the browse is down: `poll` ignores a negative fd, so
        // the wait below still paces the loop and still serves whatever
        // TXT watches are left.
        let mut fds = vec![browse.as_ref().map_or(-1, Browse::fd)];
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
        let mut browse_failed = None;

        if ready_fds.first() == Some(&true) {
            if let Some(handle) = browse.as_mut() {
                match handle.read() {
                    Ok(events) => {
                        for event in events {
                            changed |=
                                apply_browse_event(&mut watched, &mut pending, event, interface);
                        }
                    }
                    Err(error) => browse_failed = Some(error),
                }
            }
        }

        // R-24: this used to end the thread, which made "the daemon
        // hiccuped once" and "this machine will never discover anything
        // again until Bench restarts" the same event. Drop the dead
        // handle, say the list is not being kept up any more, and start
        // another one in a moment.
        if let Some(error) = browse_failed {
            browse = None;
            restart_at = browse_read_failed(shared, error);
            continue;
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

        changed |= retry_pending(&mut watched, &mut pending, interface);

        if changed {
            shared.publish(watched.values().map(|w| w.node.clone()).collect());
        }
    }
}

/// One announcement the daemon has made that has not resolved to a host
/// and port yet, and when to try it again.
///
/// This is the whole of R-24's discovery fix: an instance announced while
/// its interface is still settling used to be dropped on the floor.
#[derive(Debug, Clone)]
struct Pending {
    event: dnssd::BrowseEvent,
    next_try: Instant,
    /// How many times resolving it has already failed, which is what the
    /// backoff is computed from.
    attempts: u32,
}

/// How long to wait before the `attempts`-th retry: [`RESOLVE_RETRY`]
/// doubling up to [`RESOLVE_RETRY_MAX`].
fn backoff(attempts: u32) -> Duration {
    let factor = 1u32.checked_shl(attempts.min(16)).unwrap_or(u32::MAX);
    RESOLVE_RETRY.saturating_mul(factor).min(RESOLVE_RETRY_MAX)
}

/// Files an announcement to try again, unless the same one is already
/// waiting — the daemon repeats itself, and a repeat must not reset a
/// backoff that is doing its job.
fn remember_pending(pending: &mut Vec<Pending>, event: dnssd::BrowseEvent) {
    if pending
        .iter()
        .any(|p| p.event.name == event.name && p.event.interface_index == event.interface_index)
    {
        return;
    }
    pending.push(Pending {
        next_try: Instant::now() + backoff(0),
        attempts: 0,
        event,
    });
}

/// Resolves whatever is due and files the rest for later. Returns whether
/// the published list would look different.
fn retry_pending(
    watched: &mut BTreeMap<String, Watched>,
    pending: &mut Vec<Pending>,
    interface: InterfaceIndex,
) -> bool {
    if pending.is_empty() {
        return false;
    }
    let now = Instant::now();
    let mut changed = false;
    let mut still = Vec::with_capacity(pending.len());

    for mut item in std::mem::take(pending) {
        if item.next_try > now {
            still.push(item);
            continue;
        }
        // It resolved on another interface while this one was waiting, so
        // this announcement is no longer a node to find — it is one more
        // interface for a node we already have.
        if let Some(entry) = watched.get_mut(&item.event.name) {
            let index = item.event.interface_index;
            if !entry.node.interface_indices.contains(&index) {
                entry.node.interface_indices.push(index);
                entry.node.interface_indices.sort_unstable();
                changed = true;
            }
            continue;
        }
        if resolve_into(watched, &item.event, interface) {
            changed = true;
            continue;
        }
        item.attempts = item.attempts.saturating_add(1);
        item.next_try = now + backoff(item.attempts);
        still.push(item);
    }

    *pending = still;
    changed
}

/// Resolves one announcement to a host and port and files the node it
/// describes. `false` when the daemon had no answer within
/// [`RESOLVE_TIMEOUT`] — which is a "not yet", not a "no".
fn resolve_into(
    watched: &mut BTreeMap<String, Watched>,
    event: &dnssd::BrowseEvent,
    interface: InterfaceIndex,
) -> bool {
    // The browse is pinned to one interface, so the announcement can only
    // have arrived over it: the resolve and the TXT watch go to the same
    // place rather than being widened back out to "wherever this name
    // answers", which would undo the narrowing a line at a time.
    let resolved = match dnssd::resolve(
        &event.name,
        &event.service_type,
        &event.domain,
        interface,
        RESOLVE_TIMEOUT,
    ) {
        Ok(Some(resolved)) => resolved,
        Ok(None) | Err(_) => return false,
    };
    // Best-effort: a node that has just resolved is still worth listing
    // and still connectable by name even when this second lookup times out
    // or this build has no DNS-SD address query to make.
    let address = dnssd::resolve_address(&resolved.host, interface, ADDRESS_TIMEOUT)
        .ok()
        .flatten();
    let node =
        DiscoveredNode::from_parts(event.name.clone(), resolved, address, event.interface_index);
    let watch = TxtWatch::start(&node.fullname, interface).ok();
    watched.insert(event.name.clone(), Watched { node, watch });
    true
}

/// Adds, extends or removes an instance. Returns whether the published
/// list would look different.
fn apply_browse_event(
    watched: &mut BTreeMap<String, Watched>,
    pending: &mut Vec<Pending>,
    event: dnssd::BrowseEvent,
    interface: InterfaceIndex,
) -> bool {
    if !event.added {
        // An instance going away takes any unresolved announcement of it
        // with it: there is nothing left to keep trying to find.
        pending.retain(|p| {
            p.event.name != event.name || p.event.interface_index != event.interface_index
        });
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

    if resolve_into(watched, &event, interface) {
        return true;
    }
    // Announced and not resolvable *yet* — which is what an interface
    // coming back looks like, and what R-24 found this dropping on the
    // floor. Keep it and try again rather than losing the node until the
    // next restart.
    remember_pending(pending, event);
    false
}

/// What a browse read failing does to what we know: nothing.
///
/// **R-27.** This used to clear `watched` and publish an empty list, on the
/// theory that a dead browse handle meant a network we could no longer
/// vouch for. But a TXT watch failing one branch above is already handled
/// as "that node's problem, not the browse's" — and a browse read failing
/// is exactly as recoverable: the daemon replays every instance it knows to
/// a new browse (see the module docs), so there is nothing to reconcile
/// once it restarts. Discarding every row for [`BROWSE_RESTART`] every time
/// the daemon hiccups is what made a browse restarting look, to an
/// operator mid-patch, like the whole network vanishing.
///
/// **The trade this makes, which a consumer of this crate needs to know.**
/// `watched` is only ever pruned by a Remove event (see
/// [`apply_browse_event`]), and a new browse replays the instances that
/// exist *now* as Adds — it does not report what went away while the old
/// handle was dead. So a node that disappears inside the
/// [`BROWSE_RESTART`] window is never contradicted and stays in the
/// published list. That is deliberate: clearing the list to stay
/// perfectly reconciled is precisely the flicker R-27 removed, and two
/// seconds is a small window to be wrong in. But it means **the published
/// list is not self-correcting across a browse restart**, and a consumer
/// must age out entries it can no longer reach rather than trusting
/// presence in this list as proof of life. LunaLux Bench does exactly
/// that — it probes, marks a node gone quiet, and forgets it after
/// `MISSING_FORGET_AFTER` — and anything else hosting this crate
/// (`goals/app-family.md` invariant 1) needs its own equivalent.
///
/// Returns when the browse should be tried again.
fn browse_read_failed(shared: &Arc<Shared>, error: DnsSdError) -> Instant {
    shared.browsing.store(false, Ordering::Release);
    fault(
        shared,
        format!("the mDNS browse stopped: {error} — LunaLux is starting it again."),
    );
    Instant::now() + BROWSE_RESTART
}

/// Records why the list is not moving. Idempotent: a fault repeated on
/// every restart attempt must not look to a consumer like the network
/// changing every two seconds.
fn fault(shared: &Arc<Shared>, message: String) {
    let mut current = shared.fault.lock().unwrap_or_else(PoisonError::into_inner);
    if current.as_deref() == Some(message.as_str()) {
        return;
    }
    *current = Some(message);
    shared.generation.fetch_add(1, Ordering::Release);
}

/// …and clears it when whatever it described starts working again.
fn clear_fault(shared: &Arc<Shared>) {
    let mut current = shared.fault.lock().unwrap_or_else(PoisonError::into_inner);
    if current.take().is_some() {
        shared.generation.fetch_add(1, Ordering::Release);
    }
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
            address: None,
            api_versions: Vec::new(),
            api_proto: "http".into(),
            api_auth: false,
            counters: None,
            priority: None,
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

    /// The interface these bookkeeping tests browse on. Nothing here
    /// touches a daemon that would honour it — `resolve` is the only call
    /// that reaches one, and the announcements below are for names nothing
    /// answers to — but it has to be *an* interface, because there is no
    /// "every interface" to pass any more (ADR 0020).
    const HERE: InterfaceIndex = InterfaceIndex::LOCAL_ONLY;

    fn browse_event(name: &str, added: bool, interface_index: u32) -> dnssd::BrowseEvent {
        dnssd::BrowseEvent {
            added,
            interface_index,
            name: name.to_string(),
            service_type: "_nmos-node._tcp.".into(),
            domain: "local.".into(),
        }
    }

    /// R-24, the half that made the owner's converter vanish for good:
    /// an instance the daemon announces but that will not resolve yet.
    /// This name is not on anybody's network, so `dnssd::resolve` either
    /// times out (macOS) or refuses outright (anywhere else) — both the
    /// shapes a just-returned interface produces. Either way the
    /// announcement must be *kept*, not dropped.
    #[test]
    fn an_announcement_that_will_not_resolve_is_kept_to_try_again() {
        let mut watched = BTreeMap::new();
        let mut pending = Vec::new();

        let listed = apply_browse_event(
            &mut watched,
            &mut pending,
            browse_event("r24-nothing-answers-to-this", true, 21),
            HERE,
        );
        assert!(!listed, "there is nothing to show for it yet");
        assert!(watched.is_empty());
        assert_eq!(pending.len(), 1, "the announcement was thrown away");
        assert_eq!(pending[0].event.name, "r24-nothing-answers-to-this");
        assert_eq!(pending[0].attempts, 0);

        // The daemon repeating itself must not reset a backoff that is
        // already doing its job.
        apply_browse_event(
            &mut watched,
            &mut pending,
            browse_event("r24-nothing-answers-to-this", true, 21),
            HERE,
        );
        assert_eq!(pending.len(), 1, "the same announcement was filed twice");
    }

    /// The instance goes away before it ever resolved: stop looking for
    /// it, rather than retrying a device that has left the network until
    /// Bench is restarted.
    #[test]
    fn an_instance_that_leaves_before_resolving_stops_being_retried() {
        let mut watched = BTreeMap::new();
        let mut pending = vec![Pending {
            event: browse_event("gone-again", true, 21),
            next_try: Instant::now() + Duration::from_secs(60),
            attempts: 0,
        }];

        apply_browse_event(
            &mut watched,
            &mut pending,
            browse_event("gone-again", false, 21),
            HERE,
        );
        assert!(pending.is_empty(), "{pending:?}");
    }

    /// A retry for an instance that has since resolved on *another*
    /// interface is not a second node: it is one more way to reach the
    /// one already listed. This is the path that must not call
    /// `resolve` again, and must not overwrite what is there.
    #[test]
    fn a_retry_for_a_node_that_arrived_another_way_just_adds_the_interface() {
        let mut watched = BTreeMap::new();
        watched.insert(
            "box".to_string(),
            Watched {
                node: DiscoveredNode {
                    name: "box".into(),
                    priority: None,
                    interface_indices: vec![4],
                    ..converter()
                },
                watch: None,
            },
        );
        let mut pending = vec![Pending {
            event: browse_event("box", true, 21),
            next_try: Instant::now() - Duration::from_secs(1),
            attempts: 0,
        }];

        assert!(retry_pending(&mut watched, &mut pending, HERE));
        assert!(pending.is_empty(), "the retry was not retired");
        assert_eq!(watched.len(), 1, "one node, not two");
        assert_eq!(watched["box"].node.interface_indices, vec![4, 21]);

        // And doing it again changes nothing — an interface already known
        // is not news.
        let mut again = vec![Pending {
            event: browse_event("box", true, 21),
            next_try: Instant::now() - Duration::from_secs(1),
            attempts: 0,
        }];
        assert!(!retry_pending(&mut watched, &mut again, HERE));
        assert_eq!(watched["box"].node.interface_indices, vec![4, 21]);
    }

    /// Nothing due yet costs nothing: no resolve, no change, and the item
    /// is still waiting afterwards.
    #[test]
    fn a_retry_that_is_not_due_is_left_alone() {
        let mut watched = BTreeMap::new();
        let mut pending = vec![Pending {
            event: browse_event("later", true, 21),
            next_try: Instant::now() + Duration::from_secs(60),
            attempts: 0,
        }];
        assert!(!retry_pending(&mut watched, &mut pending, HERE));
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].attempts, 0,
            "an untried item was counted as tried"
        );
    }

    /// A device that announces itself and then never answers must not
    /// cost a resolve every second for as long as Bench runs.
    #[test]
    fn retrying_backs_off_and_stops_getting_slower_at_the_ceiling() {
        assert_eq!(backoff(0), RESOLVE_RETRY);
        assert_eq!(backoff(1), RESOLVE_RETRY * 2);
        assert_eq!(backoff(2), RESOLVE_RETRY * 4);
        assert_eq!(backoff(20), RESOLVE_RETRY_MAX, "no overflow, no runaway");
        assert_eq!(backoff(u32::MAX), RESOLVE_RETRY_MAX);
        assert!(
            (0..u16::MAX as u32)
                .step_by(97)
                .all(|n| backoff(n) <= RESOLVE_RETRY_MAX),
            "the backoff went past its ceiling"
        );
    }

    /// R-27, at the level the loop actually acts on: a browse read failing
    /// must mark the browse as not running without discarding what it had
    /// already found. `browse_read_failed` is exactly the code path
    /// `run()`'s failed-`read()` branch takes; there is nothing left in
    /// that branch that touches `watched` or publishes anything, so this
    /// is the whole of the fix, exercised directly.
    #[test]
    fn a_browse_read_failing_does_not_empty_the_published_list() {
        let shared = Arc::new(Shared::default());
        shared.publish(vec![converter()]);
        shared.browsing.store(true, Ordering::Release);
        assert!(shared
            .fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none());

        let restart_at = browse_read_failed(
            &shared,
            DnsSdError::Failed {
                call: "DNSServiceProcessResult",
                code: -1,
                detail: "kDNSServiceErr_Unknown".to_string(),
            },
        );

        assert!(
            !shared.browsing.load(Ordering::Acquire),
            "not looking is true while the browse is down"
        );
        assert_eq!(
            shared
                .nodes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            1,
            "the list must not empty just because the browse hiccupped"
        );
        assert!(
            shared
                .fault
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some(),
            "a page needs to be told why"
        );
        assert!(restart_at > Instant::now());
    }

    #[test]
    fn a_node_seen_on_three_interfaces_is_one_node_until_the_last_one_goes() {
        let mut watched = BTreeMap::new();
        let mut pending = Vec::new();
        let name = "fake-node".to_string();
        // Built by hand rather than through a browse event, because
        // resolving needs a daemon and this is about the bookkeeping.
        watched.insert(
            name.clone(),
            Watched {
                node: DiscoveredNode {
                    priority: None,
                    interface_indices: vec![4],
                    ..converter()
                },
                watch: None,
            },
        );
        let event = |added, index| browse_event(&name, added, index);

        apply_browse_event(&mut watched, &mut pending, event(true, 11), HERE);
        apply_browse_event(&mut watched, &mut pending, event(true, 15), HERE);
        assert_eq!(watched.len(), 1, "one node, three interfaces");
        assert_eq!(watched[&name].node.interface_indices, vec![4, 11, 15]);

        // A second announcement on an interface already known changes
        // nothing at all.
        assert!(!apply_browse_event(
            &mut watched,
            &mut pending,
            event(true, 11),
            HERE
        ));

        apply_browse_event(&mut watched, &mut pending, event(false, 11), HERE);
        apply_browse_event(&mut watched, &mut pending, event(false, 15), HERE);
        assert_eq!(watched.len(), 1, "still reachable on interface 4");

        assert!(apply_browse_event(
            &mut watched,
            &mut pending,
            event(false, 4),
            HERE
        ));
        assert!(watched.is_empty(), "the last interface reported it gone");
        assert!(pending.is_empty(), "nothing here ever failed to resolve");
    }
}
