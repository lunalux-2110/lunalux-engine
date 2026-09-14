//! Joining a registry: the IS-04 Registration API, from the node's side.
//!
//! **ADR 0021** — *registry-agnostic, never cornered*. LunaLux discovers
//! and is discovered peer-to-peer today (M6-03), and that stays the floor.
//! This is the other two deployment situations: a plant that runs a
//! registry — ours or, far more often, somebody else's — where a node is
//! expected to go and announce itself rather than wait to be browsed.
//!
//! Everything here depends only on the standard Registration API. That is
//! the anti-corner guarantee ADR 0021 calls its load-bearing decision, and
//! it is why this was written against the AMWA reference registry
//! (`nmos-cpp`) rather than against LunaLux's own: a node and a registry
//! written by the same people, tested only against each other, drift from
//! the specification together and nobody finds out until a real plant says
//! no.
//!
//! # The three things this does
//!
//! 1. **Find a registry**, two ways. Browse
//!    [`REGISTRATION_SERVICE`](crate::discovery::REGISTRATION_SERVICE) over
//!    DNS-SD, and accept one an operator typed. A typed address is
//!    authoritative; discovery fills in when there is none — the same
//!    discovered-vs-typed precedence ADR 0020 uses for interfaces.
//! 2. **Register and keep registered.** POST the node, its device, then
//!    its sources, flows, senders and receivers, in that order, because
//!    each points at the one before it. Then heartbeat, because a registry
//!    forgets a node that goes quiet.
//! 3. **Fail over without flapping.** `pri` orders the registries; we hold
//!    **one** registration at a time; when the active registry stops
//!    answering we re-register the whole set with the next one, because a
//!    registry has no memory of a node it never heard from.
//!
//! And the fourth thing, which is the one worth stating as a rule: **with
//! no registry anywhere, nothing changes.** No registry found and none
//! configured is not a degraded mode or a fallback that rots — it is the
//! zero-config path this project started from, and a registry appearing
//! later is joined without a restart.
//!
//! # What this crate does *not* model
//!
//! The resources. They belong to `lunalux-nmos-node`, which is a separate
//! crate with no dependency in either direction (see that crate's docs on
//! why the client half and the node half are kept apart). A host hands in
//! a [`ResourceSet`] of the documents its node is already serving, so what
//! reaches a registry is what a controller reading our Node API would see,
//! and the two cannot drift. Re-modelling them here would be a second
//! opinion about IS-04 inside one program.
//!
//! # Measured against the reference registry, not assumed
//!
//! Two behaviours of `nmos-cpp` that a reading of the specification alone
//! would not have predicted, both found at the keyboard (N-04):
//!
//! - **Resource ids are validated against RFC 4122 strictly**, not just
//!   against the hyphenated shape: the version nibble must be 1–5 and the
//!   variant nibble 8–b. An id like `11111111-2222-3333-4444-555555555555`
//!   is refused with a schema error that names no field.
//!   `lunalux-nmos-node` already stamps both, and its own tests pin the
//!   pattern, so this costs us nothing — but it is why
//!   [`RegistrationError::Rejected`] carries the registry's `debug` text
//!   instead of swallowing it.
//! - **A heartbeat for a node the registry does not hold answers 404**,
//!   which is the registry saying *I have forgotten you* rather than *you
//!   are gone*. It is the ordinary consequence of a registry restarting,
//!   and the right answer is to register the full set again with the same
//!   registry — not to fail over to another one.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::discovery::{
    ApiVersion, DiscoveredNode, NodeBrowser, REGISTER_SERVICE, REGISTRATION_SERVICE,
    SUPPORTED_API_VERSIONS,
};
use crate::dnssd::{DnsSdError, InterfaceIndex};
use crate::http::{HttpTransport, Method, TcpTransport, TransportError};

/// How often we tell the registry we are still here.
///
/// The reference registry garbage-collects a node whose health has not
/// moved for 12 s (`registration_expiry_interval`), and IS-04's own
/// guidance is a heartbeat every 5 s against that default. Two missed
/// heartbeats still leave a margin, which is the point of the ratio.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// How patient one request to a registry is.
///
/// Shorter than the node client's default: a registry that has stopped
/// answering is a registry to fail over *from*, and the whole failover has
/// to fit inside the garbage-collection window that is about to forget us
/// anyway.
pub const REGISTRY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a registry that just failed is left alone before it is
/// considered again.
///
/// This is half of the no-flapping rule ADR 0021 asks for. A registry
/// being restarted answers, refuses, answers, refuses; without a cooldown
/// a node follows every one of those edges and re-posts its whole resource
/// set each time.
pub const FAILED_COOLDOWN: Duration = Duration::from_secs(30);

/// How long a **better** registry has to have been continuously present
/// before we leave a working one for it.
///
/// The other half of the no-flapping rule. Returning to a higher-priority
/// registry is allowed (ADR 0021 §4) and worth doing — that is what the
/// priority is *for* — but a registry that has just appeared has not yet
/// shown it is staying, and moving to it costs a full re-registration.
pub const PREFER_SETTLE: Duration = Duration::from_secs(10);

/// How often the registrar looks at its world: whether a heartbeat is due,
/// whether the resources changed, whether a better registry has appeared.
const TICK: Duration = Duration::from_millis(250);

/// How long the whole set is given to come off a registry on a clean exit.
///
/// A planned shutdown deregisters so the operator's controller stops
/// listing this machine immediately rather than waiting out the
/// registry's garbage collection. But an exit must not *hang* on a
/// registry that has itself gone away, so the attempt is bounded and a
/// failure is simply left to the heartbeat lapse — which is the mechanism
/// that covers a crash anyway.
const DEREGISTER_BUDGET: Duration = Duration::from_secs(2);

// ------------------------------------------------------------- the resources

/// Which IS-04 resource a document is.
///
/// The order of the variants **is** the order they must be registered in:
/// a device names its node, a flow names its source, a sender names its
/// flow and its device. A registry is entitled to refuse a resource whose
/// parent it has not been told about, so this is a correctness constraint
/// and not a tidiness one — which is why [`ResourceSet`] is shaped to make
/// the order impossible to get wrong rather than leaving it to a caller to
/// remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceKind {
    Node,
    Device,
    Source,
    Flow,
    Sender,
    Receiver,
}

impl ResourceKind {
    /// The `type` field of a registration POST: `"node"`, `"device"`, …
    pub fn as_type(self) -> &'static str {
        match self {
            ResourceKind::Node => "node",
            ResourceKind::Device => "device",
            ResourceKind::Source => "source",
            ResourceKind::Flow => "flow",
            ResourceKind::Sender => "sender",
            ResourceKind::Receiver => "receiver",
        }
    }

    /// The path segment a DELETE uses: the plural, `"nodes"`, `"devices"`, …
    pub fn collection(self) -> &'static str {
        match self {
            ResourceKind::Node => "nodes",
            ResourceKind::Device => "devices",
            ResourceKind::Source => "sources",
            ResourceKind::Flow => "flows",
            ResourceKind::Sender => "senders",
            ResourceKind::Receiver => "receivers",
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_type())
    }
}

/// Everything one node wants a registry to know, in dependency order.
///
/// Built by the **host** from the node it is already serving — for LunaLux
/// Bench, by reading its own Node API — so that the documents a registry
/// holds are the documents a controller reading this machine directly
/// would get. There is deliberately no way to build one of these out of
/// anything but whole IS-04 resource documents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSet {
    /// The node's own `self` resource.
    pub node: Value,
    /// The node's devices. One, for LunaLux (ADR 0018).
    pub devices: Vec<Value>,
    pub sources: Vec<Value>,
    pub flows: Vec<Value>,
    pub senders: Vec<Value>,
    pub receivers: Vec<Value>,
}

impl ResourceSet {
    /// A set with `node` as its node resource and nothing else yet.
    pub fn new(node: Value) -> Self {
        Self {
            node,
            ..Self::default()
        }
    }

    /// The node's id — what a heartbeat is addressed to.
    ///
    /// `None` when the node document has no readable `id`, which is a host
    /// that has handed in something that is not an IS-04 node.
    pub fn node_id(&self) -> Option<&str> {
        self.node.get("id")?.as_str()
    }

    /// Every resource, parents before children.
    ///
    /// This is the order a registration walks and the **reverse** of the
    /// order a deregistration does.
    pub fn in_order(&self) -> Vec<(ResourceKind, &Value)> {
        let mut all = vec![(ResourceKind::Node, &self.node)];
        for (kind, group) in [
            (ResourceKind::Device, &self.devices),
            (ResourceKind::Source, &self.sources),
            (ResourceKind::Flow, &self.flows),
            (ResourceKind::Sender, &self.senders),
            (ResourceKind::Receiver, &self.receivers),
        ] {
            all.extend(group.iter().map(|value| (kind, value)));
        }
        all
    }

    /// Every resource keyed by what identifies it, for working out what
    /// changed since the last time we posted.
    fn by_id(&self) -> BTreeMap<(ResourceKind, String), Value> {
        self.in_order()
            .into_iter()
            .filter_map(|(kind, value)| {
                let id = value.get("id")?.as_str()?.to_string();
                Some(((kind, id), value.clone()))
            })
            .collect()
    }

    /// Whether this set holds a usable node resource at all.
    fn is_usable(&self) -> bool {
        self.node_id().is_some()
    }
}

// ----------------------------------------------------------------- addresses

/// How a registry came to be known about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    /// An operator typed it into `[registry]`. Authoritative: when one is
    /// set, discovery is not consulted.
    Manual,
    /// Found by browsing `_nmos-registration._tcp` on the NMOS link.
    Discovered,
}

impl fmt::Display for RegistrySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RegistrySource::Manual => "configured",
            RegistrySource::Discovered => "discovered",
        })
    }
}

/// One registry we could join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryAddress {
    /// What a person would call it: the advertised instance name, or the
    /// address itself when it was typed.
    pub name: String,
    pub host: String,
    pub port: u16,
    /// The Registration API version to speak — the highest this client and
    /// that registry have in common.
    pub api_version: ApiVersion,
    /// `pri`, lower preferred. A typed address has none and sorts first
    /// regardless: an operator who named a registry has already chosen.
    pub priority: Option<u32>,
    pub source: RegistrySource,
}

impl RegistryAddress {
    /// A registry an operator typed, spoken to over the newest
    /// Registration API this client knows.
    ///
    /// There is nothing to negotiate against: a typed address carries no
    /// TXT record, so this is the one place a version is assumed rather
    /// than agreed. A registry that does not serve it says 404 and
    /// [`RegistrationError::NoSuchRegistry`] names the address, which is
    /// the acceptance criterion about a wrong manual address failing by
    /// name rather than silently.
    pub fn typed(host: impl Into<String>, port: u16) -> RegistryAddress {
        let host = host.into();
        RegistryAddress {
            name: format!("{host}:{port}"),
            host,
            port,
            api_version: *SUPPORTED_API_VERSIONS
                .last()
                .expect("this client supports at least one API version"),
            priority: None,
            source: RegistrySource::Manual,
        }
    }

    /// A registry found on the network, or `None` when it advertises
    /// nothing this client can speak.
    pub fn discovered(found: &DiscoveredNode) -> Option<RegistryAddress> {
        if !found.api_proto.eq_ignore_ascii_case("http") {
            return None;
        }
        let api_version = found.api_version()?;
        // The address the browse itself resolved, on the interface the
        // browse was pinned to — never the system resolver's unscoped
        // answer, for the reason `discovery`'s own docs give (R-26).
        let host = found
            .address
            .map(|address| address.to_string())
            .unwrap_or_else(|| found.host_name().to_string());
        Some(RegistryAddress {
            name: found.name.clone(),
            host,
            port: found.port,
            api_version,
            priority: found.priority,
            source: RegistrySource::Discovered,
        })
    }

    /// `host:port`, for a message that has to name where we went.
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Where its Registration API lives.
    fn base_path(&self) -> String {
        format!("/x-nmos/registration/{}", self.api_version)
    }

    /// The failover order: priority first (absent sorts as the spec's
    /// default of 100), then the name, so that two registries at the same
    /// priority are chosen between in a way that does not change from one
    /// browse to the next.
    fn rank(&self) -> (u32, String) {
        (self.priority.unwrap_or(100), self.name.clone())
    }
}

impl fmt::Display for RegistryAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.endpoint(), self.source)
    }
}

// -------------------------------------------------------------------- errors

/// What can go wrong joining a registry, in the words an operator needs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    /// Nothing answered at that address.
    #[error("no NMOS registry answered at {endpoint}")]
    Unreachable { endpoint: String, detail: String },

    /// Something answered, but there is no Registration API there.
    ///
    /// The named failure a wrong manual address gets: a web server, the
    /// wrong port, or a registry that does not serve the version we asked
    /// for. Distinguished from [`RegistrationError::Unreachable`] because
    /// the two send an operator to different places — one to the cable,
    /// one to the address they typed.
    #[error("{endpoint} answered, but it is not an NMOS registry")]
    NoSuchRegistry { endpoint: String, detail: String },

    /// The registry refused a resource document.
    ///
    /// Carries the registry's own `debug` text, which is where a schema
    /// validation failure says what it disliked — and, for the reference
    /// registry, often the *only* place: its message names no field.
    #[error("the registry at {endpoint} refused this machine's {kind} ({status})")]
    Rejected {
        endpoint: String,
        kind: ResourceKind,
        status: u16,
        /// The registry's error body, verbatim, for a log.
        detail: String,
    },

    /// The registry already holds this resource under a different node.
    ///
    /// IS-04's 409. Two LunaLux installations sharing an identity file is
    /// the way this happens in practice — the same machine restored onto
    /// two Macs — and it is worth saying plainly, because re-posting will
    /// never fix it.
    #[error("the registry at {endpoint} already has this machine's {kind} under another node")]
    Conflict {
        endpoint: String,
        kind: ResourceKind,
    },

    /// The host handed in something that is not an IS-04 node document.
    #[error("this machine's NMOS node has no readable id, so it cannot be registered")]
    NoNodeId,
}

impl RegistrationError {
    /// One sentence on what to do about it, in the house style: the
    /// message says what is wrong, this says what to do.
    pub fn what_to_do(&self) -> String {
        match self {
            RegistrationError::Unreachable { endpoint, .. } => format!(
                "Check that {endpoint} is the right address for the registry and that this \
                 machine's NMOS link can reach it. LunaLux keeps working without a registry \
                 in the meantime."
            ),
            RegistrationError::NoSuchRegistry { endpoint, .. } => format!(
                "Something else is answering at {endpoint}. Check the address and port against \
                 the registry's own settings — an NMOS registry serves /x-nmos/registration/."
            ),
            RegistrationError::Rejected { detail, .. } => format!(
                "The registry rejected what this machine sent, which is a fault to report \
                 rather than something you did. The registry said: {detail}"
            ),
            RegistrationError::Conflict { .. } => {
                "Another node is registered with this machine's resource ids. If two machines \
                 were set up by copying one LunaLux folder, delete nmos-node-state.txt on one \
                 of them and restart it so it takes new ids."
                    .to_string()
            }
            RegistrationError::NoNodeId => {
                "This is a fault in LunaLux rather than in your setup — report it.".to_string()
            }
        }
    }

    /// Whether this failure means *this registry is no good right now*, so
    /// the registrar should move to the next one.
    ///
    /// A refusal is not one of these. A registry that answers and says no
    /// is a registry that is alive and disagrees with us; failing over
    /// would take that same disagreement to the next registry and back
    /// again, which is a flap with extra steps.
    fn is_the_registrys_fault(&self) -> bool {
        matches!(
            self,
            RegistrationError::Unreachable { .. } | RegistrationError::NoSuchRegistry { .. }
        )
    }
}

// ------------------------------------------------------------------ the API

/// The IS-04 Registration API as three verbs, over any transport.
///
/// Split from the [`Registrar`] that drives it so that the protocol can be
/// tested without a thread, a clock or a socket — a fake transport answers
/// it exactly as the recorded-device fixtures answer the node client.
#[derive(Debug, Clone)]
pub struct RegistrationApi<T: HttpTransport> {
    transport: T,
    base: String,
    endpoint: String,
}

impl RegistrationApi<TcpTransport> {
    /// Talks to a registry over TCP, with [`REGISTRY_TIMEOUT`] patience.
    pub fn connect(address: &RegistryAddress) -> RegistrationApi<TcpTransport> {
        RegistrationApi::with_transport(
            TcpTransport::new(address.host.clone(), address.port, REGISTRY_TIMEOUT),
            address,
        )
    }
}

impl<T: HttpTransport> RegistrationApi<T> {
    /// The same API over a transport a caller supplies — a test's, or one
    /// with different patience.
    pub fn with_transport(transport: T, address: &RegistryAddress) -> RegistrationApi<T> {
        RegistrationApi {
            base: address.base_path(),
            endpoint: address.endpoint(),
            transport,
        }
    }

    /// Registers or updates one resource. `true` when the registry created
    /// it (201) rather than updating one it already had (200).
    ///
    /// Both are success and neither is worth acting on differently: a node
    /// that restarts inside the garbage-collection window updates what is
    /// there, and one that restarts outside it creates. The distinction is
    /// returned because it is the only way to *count* what a registration
    /// actually did, which is what the status line reports.
    pub fn register(
        &self,
        kind: ResourceKind,
        resource: &Value,
    ) -> Result<bool, RegistrationError> {
        let body = serde_json::json!({ "type": kind.as_type(), "data": resource }).to_string();
        let path = format!("{}/resource", self.base);
        let response = self.send(Method::Post, &path, Some(&body))?;
        match response.status {
            201 => Ok(true),
            200 => Ok(false),
            409 => Err(RegistrationError::Conflict {
                endpoint: self.endpoint.clone(),
                kind,
            }),
            // A registry that does not serve this version of the API has
            // no /resource to post to. That is the wrong-address case, not
            // a rejected document.
            404 => Err(RegistrationError::NoSuchRegistry {
                endpoint: self.endpoint.clone(),
                detail: format!("there is no {path} at this address"),
            }),
            status => Err(RegistrationError::Rejected {
                endpoint: self.endpoint.clone(),
                kind,
                status,
                detail: debug_line(&response.body),
            }),
        }
    }

    /// Tells the registry this node is still here.
    ///
    /// `Ok(true)` means it agreed. **`Ok(false)` means it answered 404** —
    /// it has no such node, so it has forgotten us (a restart, or a
    /// garbage collection we were too slow to prevent). That is a
    /// re-registration with *this* registry, not a reason to leave it, and
    /// keeping it out of the error type is what stops it being treated as
    /// one.
    pub fn heartbeat(&self, node_id: &str) -> Result<bool, RegistrationError> {
        let path = format!("{}/health/nodes/{node_id}", self.base);
        let response = self.send(Method::Post, &path, None)?;
        match response.status {
            200 | 201 => Ok(true),
            404 => Ok(false),
            status => Err(RegistrationError::Rejected {
                endpoint: self.endpoint.clone(),
                kind: ResourceKind::Node,
                status,
                detail: debug_line(&response.body),
            }),
        }
    }

    /// Takes one resource off the registry. `true` when it was there.
    pub fn deregister(&self, kind: ResourceKind, id: &str) -> Result<bool, RegistrationError> {
        let path = format!("{}/resource/{}/{id}", self.base, kind.collection());
        let response = self.send(Method::Delete, &path, None)?;
        match response.status {
            // 204 is what the reference registry answers; 200 is allowed.
            200 | 204 => Ok(true),
            // Already gone. Asking for something to be removed and being
            // told it is not there is the outcome we wanted.
            404 => Ok(false),
            status => Err(RegistrationError::Rejected {
                endpoint: self.endpoint.clone(),
                kind,
                status,
                detail: debug_line(&response.body),
            }),
        }
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&str>,
    ) -> Result<crate::http::HttpResponse, RegistrationError> {
        self.transport
            .request(method, path, body)
            .map_err(|error| match error {
                TransportError::Unreachable(detail) | TransportError::TimedOut(detail) => {
                    RegistrationError::Unreachable {
                        endpoint: self.endpoint.clone(),
                        detail,
                    }
                }
                TransportError::Protocol(detail) => RegistrationError::NoSuchRegistry {
                    endpoint: self.endpoint.clone(),
                    detail,
                },
            })
    }
}

/// The first useful line of a registry's error body.
///
/// IS-04 error bodies carry `error` and `debug`; the reference registry
/// puts the whole schema complaint in `debug`, which is the part worth
/// keeping. Falls back to the raw body, trimmed, for a registry that sends
/// something else.
fn debug_line(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if let Some(parsed) = parsed {
        let debug = parsed.get("debug").and_then(Value::as_str).unwrap_or("");
        let error = parsed.get("error").and_then(Value::as_str).unwrap_or("");
        let joined = match (error.trim(), debug.trim()) {
            ("", "") => String::new(),
            (error, "") => error.to_string(),
            ("", debug) => debug.to_string(),
            (error, debug) => format!("{error}: {debug}"),
        };
        if !joined.is_empty() {
            return truncate(&joined);
        }
    }
    truncate(body.trim())
}

/// Registry error bodies can be enormous — the reference registry echoes
/// the whole document it refused — and this ends up in a log line and,
/// sometimes, in front of a person.
fn truncate(text: &str) -> String {
    const LIMIT: usize = 400;
    if text.chars().count() <= LIMIT {
        return text.to_string();
    }
    let kept: String = text.chars().take(LIMIT).collect();
    format!("{kept}…")
}

// -------------------------------------------------------------- what to show

/// What this machine's registration is doing, for the panel that has to
/// say so.
///
/// Operator legibility is the point of the whole NMOS arc, and a node that
/// silently is or is not on a registry is the thing this exists to
/// prevent. Every field here is something a person at a bench asks out
/// loud: is there a registry, which one, did we get on it, and if not why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationStatus {
    pub state: RegistrationState,
    /// The registry we are on, or trying to be on.
    pub active: Option<RegistryAddress>,
    /// Every registry known about right now, in failover order.
    pub known: Vec<RegistryAddress>,
    /// How many resources are currently registered with `active`.
    pub registered: usize,
    /// The last failure, if the current state is owed an explanation.
    pub fault: Option<String>,
}

impl Default for RegistrationStatus {
    fn default() -> Self {
        Self {
            state: RegistrationState::NoRegistry,
            active: None,
            known: Vec::new(),
            registered: 0,
            fault: None,
        }
    }
}

/// The four things a node's registration can be doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationState {
    /// No registry configured and none discovered. **Not a fault** — this
    /// is the peer-to-peer path, and it is the floor rather than a
    /// degradation (ADR 0021 §1).
    NoRegistry,
    /// A registry is known and we are posting our resources to it.
    Registering,
    /// On a registry, heartbeating.
    Registered,
    /// The registry we were on stopped answering, and we are moving to
    /// another one — or waiting for one to come back.
    FailingOver,
}

impl RegistrationStatus {
    /// One short, honest line for the NMOS panel.
    ///
    /// Short sentences rather than a paragraph: the operator-facing copy
    /// rule is that a wall of text does not get read.
    pub fn line(&self) -> String {
        match (self.state, &self.active) {
            (RegistrationState::NoRegistry, _) => {
                "No NMOS registry. This machine is discoverable directly.".to_string()
            }
            (RegistrationState::Registering, Some(registry)) => {
                format!(
                    "Joining the {} registry at {}.",
                    registry.source,
                    registry.endpoint()
                )
            }
            (RegistrationState::Registered, Some(registry)) => format!(
                "Registered with the {} registry at {} ({} resources).",
                registry.source,
                registry.endpoint(),
                self.registered
            ),
            // Deliberately not "lost": this is also what a typed address
            // with a typo in it looks like, where the registry was never
            // had in the first place. The *reason* rides beside this in
            // [`RegistrationStatus::fault`], which names the failure; the
            // one thing this must do is name the registry, or an operator
            // reading it has nothing to check.
            (RegistrationState::FailingOver, Some(registry)) => format!(
                "Not registered with the {} registry at {} — still trying.",
                registry.source,
                registry.endpoint()
            ),
            // A state that names no registry can only be one we have just
            // left; saying so beats saying nothing.
            (_, None) => "Looking for an NMOS registry.".to_string(),
        }
    }
}

// ----------------------------------------------------------- the registrar

/// What a host tells the registrar about where to look.
#[derive(Debug, Clone)]
pub struct RegistrarConfig {
    /// The registry an operator typed, if any. **Authoritative**: when
    /// this is set, discovery is not consulted at all.
    pub manual: Option<RegistryAddress>,
    /// The NMOS link to browse for registries on (ADR 0020). `None`
    /// disables discovery, which is what a host with no usable link — or
    /// a test — wants; it is never a licence to browse everywhere.
    pub interface: Option<InterfaceIndex>,
}

/// Browses this network for registries, under both names one answers to.
///
/// A registry advertises its Registration API as `_nmos-registration._tcp`
/// for IS-04 v1.0–v1.2 and as `_nmos-register._tcp` for v1.3 — the AMWA
/// reference registry publishes both. So this is two browses whose results
/// are one list: a registry reachable at the same address under two names
/// is **one registry**, not two candidates to fail over between.
///
/// Both browses are pinned to the NMOS link and nowhere else, for the
/// reason [`crate::discovery`]'s own docs give at length.
#[derive(Debug)]
pub struct RegistryBrowser {
    browsers: Vec<NodeBrowser>,
}

impl RegistryBrowser {
    /// Starts looking on `interface`.
    ///
    /// Fails only when the machine has no DNS-SD at all. A network with no
    /// registry on it is an empty list, which is a first-class answer.
    pub fn start(interface: InterfaceIndex) -> Result<RegistryBrowser, DnsSdError> {
        let browsers = [REGISTRATION_SERVICE, REGISTER_SERVICE]
            .into_iter()
            .map(|service| NodeBrowser::start_service(service, interface))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RegistryBrowser { browsers })
    }

    /// Every registry found, best first, each appearing once.
    pub fn registries(&self) -> Vec<RegistryAddress> {
        let mut found: Vec<RegistryAddress> = self
            .browsers
            .iter()
            .flat_map(NodeBrowser::nodes)
            .filter_map(|node| RegistryAddress::discovered(&node))
            .collect();
        found.sort_by_key(RegistryAddress::rank);
        // Same address, same registry — whichever name it was found
        // under. Deduplicating *after* the sort keeps the better-ranked
        // of two records for one endpoint, which is what a registry that
        // advertises a `pri` under one name and not the other leaves us.
        let mut seen = Vec::new();
        found.retain(|registry| {
            let endpoint = registry.endpoint();
            if seen.contains(&endpoint) {
                return false;
            }
            seen.push(endpoint);
            true
        });
        found
    }
}

/// Everything the registrar thread publishes and everything that stops it.
#[derive(Debug, Default)]
struct Shared {
    status: Mutex<RegistrationStatus>,
    stop: AtomicBool,
}

impl Shared {
    fn publish(&self, status: RegistrationStatus) {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }
}

/// How the registrar asks its host what to register.
///
/// Called on the registrar's own thread, every tick, so it must be cheap
/// and must not block: for LunaLux Bench it is a handful of reads off the
/// node's lock. Returning the *current* set every time — rather than being
/// handed changes as they happen — is what makes a resource appearing or
/// disappearing (an OBS source arriving, ADR 0022) reach the registry
/// without anything having to remember to say so.
pub trait Resources: Send + Sync + 'static {
    /// This node's resources right now.
    fn snapshot(&self) -> ResourceSet;
}

impl<F> Resources for F
where
    F: Fn() -> ResourceSet + Send + Sync + 'static,
{
    fn snapshot(&self) -> ResourceSet {
        self()
    }
}

/// Keeps this machine's node registered with whichever registry is there.
///
/// One background thread, which is where every decision in this module
/// happens; the host reads [`Registrar::status`] and shows it. Dropping it
/// deregisters and stops.
#[derive(Debug)]
pub struct Registrar {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Registrar {
    /// Starts keeping `resources` registered.
    ///
    /// Never fails for want of a registry: no registry configured and none
    /// discoverable is [`RegistrationState::NoRegistry`], which is a
    /// working state and not an error. It fails only when the machine has
    /// a link to browse and no DNS-SD to browse it with.
    pub fn start(
        config: RegistrarConfig,
        resources: impl Resources,
    ) -> Result<Registrar, DnsSdError> {
        // A typed address is authoritative, so a browse would only be work
        // whose answer is thrown away (ADR 0021 §3).
        let browser = match (&config.manual, config.interface) {
            (None, Some(interface)) => Some(RegistryBrowser::start(interface)?),
            _ => None,
        };

        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("nmos-registration".into())
                .spawn(move || run(&config, browser.as_ref(), &resources, &shared))
                .map_err(|e| DnsSdError::Failed {
                    call: "thread::spawn",
                    code: 0,
                    detail: e.to_string(),
                })?
        };
        Ok(Registrar {
            shared,
            thread: Some(thread),
        })
    }

    /// What to show a person right now.
    pub fn status(&self) -> RegistrationStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Registrar {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The registry we are currently on, and what we have told it.
///
/// Generic over the transport for one reason: [`keep`] and [`close`] hold
/// the rules that matter here — heartbeat first, removals children-first,
/// changes parents-first — and a test that could not drive *those* would
/// have to restate them, which is a copy that drifts.
struct Session<T: HttpTransport> {
    address: RegistryAddress,
    api: RegistrationApi<T>,
    node_id: String,
    /// What has been successfully posted, so a tick can post only what
    /// moved.
    posted: BTreeMap<(ResourceKind, String), Value>,
    next_heartbeat: Instant,
}

fn run(
    config: &RegistrarConfig,
    browser: Option<&RegistryBrowser>,
    resources: &impl Resources,
    shared: &Arc<Shared>,
) {
    let mut session: Option<Session<TcpTransport>> = None;
    // When a registry may be tried again after failing us. Keyed by
    // endpoint rather than by name: a registry that comes back under a
    // different advertised name is the same machine at the same address.
    let mut cooling: BTreeMap<String, Instant> = BTreeMap::new();
    // When each currently-known registry was first seen, which is what
    // PREFER_SETTLE is measured against.
    let mut first_seen: BTreeMap<String, Instant> = BTreeMap::new();
    let mut fault: Option<String> = None;

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let known = candidates(config, browser, now, &mut first_seen);
        let wanted = resources.snapshot();

        // Leave a registry that has gone into cooldown, or that is no
        // longer advertised at all, or that a better one has displaced.
        if let Some(active) = &session {
            if should_leave(&active.address, &known, &cooling, now, &first_seen) {
                session = None;
            }
        }

        if session.is_none() {
            if let Some(address) = choose(&known, &cooling, now) {
                publish(
                    shared,
                    RegistrationState::Registering,
                    Some(&address),
                    &known,
                    0,
                    &fault,
                );
                match open(&address, &wanted) {
                    Ok(opened) => {
                        fault = None;
                        session = Some(opened);
                    }
                    Err(error) => {
                        fault = Some(format!("{error} — {}", error.what_to_do()));
                        // Only a registry that is not *there* earns a
                        // cooldown. One that answered and refused us will
                        // refuse the next one too, and cooling it down
                        // would walk the whole list for nothing.
                        if error.is_the_registrys_fault() {
                            cooling.insert(address.endpoint(), now + FAILED_COOLDOWN);
                        }
                    }
                }
            }
        }

        if let Some(active) = &mut session {
            match keep(active, &wanted) {
                Ok(()) => fault = None,
                Err(error) => {
                    fault = Some(format!("{error} — {}", error.what_to_do()));
                    if error.is_the_registrys_fault() {
                        cooling.insert(active.address.endpoint(), Instant::now() + FAILED_COOLDOWN);
                        session = None;
                    }
                }
            }
        }

        let state = match (&session, known.is_empty()) {
            (Some(_), _) => RegistrationState::Registered,
            (None, true) => RegistrationState::NoRegistry,
            // Known registries and no session: either we are mid-join or
            // every one of them has just pushed us away. Both are the same
            // sentence to an operator.
            (None, false) => RegistrationState::FailingOver,
        };
        // The registry we are on — or, when we are on none, the one we
        // just failed to get onto. Naming it either way is what turns
        // "Looking for an NMOS registry" into a sentence an operator can
        // act on: a typed address with a typo in it is the case this
        // exists for, and it is invisible if the only thing the panel can
        // say is that nothing was found.
        let (active, count) = match &session {
            Some(active) => (Some(active.address.clone()), active.posted.len()),
            None => (choose(&known, &BTreeMap::new(), now), 0),
        };
        publish(shared, state, active.as_ref(), &known, count, &fault);

        std::thread::sleep(TICK);
    }

    // A planned exit takes our resources off the registry rather than
    // leaving a controller to watch them expire.
    if let Some(active) = &session {
        close(active);
    }
}

/// Every registry worth considering, best first.
fn candidates(
    config: &RegistrarConfig,
    browser: Option<&RegistryBrowser>,
    now: Instant,
    first_seen: &mut BTreeMap<String, Instant>,
) -> Vec<RegistryAddress> {
    // A typed address wins outright — not "is preferred", wins: an
    // operator who named a registry has said which one, and quietly
    // joining a different one they never mentioned is the surprise this
    // precedence exists to prevent (ADR 0021 §3).
    if let Some(manual) = &config.manual {
        first_seen.entry(manual.endpoint()).or_insert(now);
        return vec![manual.clone()];
    }

    let found = browser.map(RegistryBrowser::registries).unwrap_or_default();

    let live: Vec<String> = found.iter().map(RegistryAddress::endpoint).collect();
    for endpoint in &live {
        first_seen.entry(endpoint.clone()).or_insert(now);
    }
    // A registry that has gone has not "been present since" anything, so
    // coming back starts its settling period again.
    first_seen.retain(|endpoint, _| live.contains(endpoint));
    found
}

/// The best registry we may try right now, or `None` when there is none to
/// try.
fn choose(
    known: &[RegistryAddress],
    cooling: &BTreeMap<String, Instant>,
    now: Instant,
) -> Option<RegistryAddress> {
    known
        .iter()
        .find(|address| match cooling.get(&address.endpoint()) {
            Some(until) => *until <= now,
            None => true,
        })
        .cloned()
}

/// Whether to give up the registry we are on.
///
/// Three reasons, and no others: it has gone into cooldown (it just failed
/// us), it is no longer advertised, or a **better** one has been there
/// long enough to be worth the move.
fn should_leave(
    active: &RegistryAddress,
    known: &[RegistryAddress],
    cooling: &BTreeMap<String, Instant>,
    now: Instant,
    first_seen: &BTreeMap<String, Instant>,
) -> bool {
    let endpoint = active.endpoint();
    if cooling.get(&endpoint).is_some_and(|until| *until > now) {
        return true;
    }
    if !known.iter().any(|address| address.endpoint() == endpoint) {
        return true;
    }
    // Returning to a higher-priority registry is allowed and must not
    // flap: the better one has to have been continuously present for
    // PREFER_SETTLE, and must not itself be in cooldown.
    known.iter().any(|address| {
        address.rank() < active.rank()
            && !cooling
                .get(&address.endpoint())
                .is_some_and(|until| *until > now)
            && first_seen
                .get(&address.endpoint())
                .is_some_and(|since| now.duration_since(*since) >= PREFER_SETTLE)
    })
}

/// Joins a registry: the full resource set, parents first.
fn open(
    address: &RegistryAddress,
    wanted: &ResourceSet,
) -> Result<Session<TcpTransport>, RegistrationError> {
    if !wanted.is_usable() {
        return Err(RegistrationError::NoNodeId);
    }
    let node_id = wanted.node_id().expect("checked just above").to_string();
    let api = RegistrationApi::connect(address);

    let mut posted = BTreeMap::new();
    for (kind, resource) in wanted.in_order() {
        api.register(kind, resource)?;
        if let Some(id) = resource.get("id").and_then(Value::as_str) {
            posted.insert((kind, id.to_string()), resource.clone());
        }
    }
    Ok(Session {
        address: address.clone(),
        api,
        node_id,
        posted,
        // The first heartbeat is a full interval away: registering *is*
        // the assertion that we are here, and the registry has just
        // stamped our health for us.
        next_heartbeat: Instant::now() + HEARTBEAT_INTERVAL,
    })
}

/// Keeps a session alive: heartbeat when one is due, and reflect any
/// resource that has appeared, changed or gone.
fn keep<T: HttpTransport>(
    session: &mut Session<T>,
    wanted: &ResourceSet,
) -> Result<(), RegistrationError> {
    if Instant::now() >= session.next_heartbeat {
        session.next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
        // 404 is the registry saying it has forgotten us — it restarted,
        // or collected us while we were not looking. Re-post everything to
        // *this* registry: it is alive and it is the one we want.
        if !session.api.heartbeat(&session.node_id)? {
            session.posted.clear();
        }
    }

    let current = wanted.by_id();

    // Gone first, children before parents, so the registry never holds a
    // sender whose flow we have already removed.
    let removed: Vec<(ResourceKind, String)> = session
        .posted
        .keys()
        .filter(|key| !current.contains_key(key))
        .cloned()
        .collect();
    for (kind, id) in removed.into_iter().rev() {
        session.api.deregister(kind, &id)?;
        session.posted.remove(&(kind, id));
    }

    // …then new and changed, parents before children.
    for (kind, resource) in wanted.in_order() {
        let Some(id) = resource.get("id").and_then(Value::as_str) else {
            continue;
        };
        let key = (kind, id.to_string());
        if session.posted.get(&key) == Some(resource) {
            continue;
        }
        session.api.register(kind, resource)?;
        session.posted.insert(key, resource.clone());
    }
    Ok(())
}

/// Takes this node off a registry on a clean exit.
///
/// Children before parents, and bounded: an exit must not hang on a
/// registry that has itself gone away. Whatever does not come off is left
/// to the heartbeat lapse, which is the same mechanism that covers a
/// crash.
fn close<T: HttpTransport>(session: &Session<T>) {
    let deadline = Instant::now() + DEREGISTER_BUDGET;
    let mut keys: Vec<(ResourceKind, String)> = session.posted.keys().cloned().collect();
    keys.sort();
    for (kind, id) in keys.into_iter().rev() {
        if Instant::now() >= deadline {
            return;
        }
        if session.api.deregister(kind, &id).is_err() {
            return;
        }
    }
}

fn publish(
    shared: &Arc<Shared>,
    state: RegistrationState,
    active: Option<&RegistryAddress>,
    known: &[RegistryAddress],
    registered: usize,
    fault: &Option<String>,
) {
    shared.publish(RegistrationStatus {
        state,
        active: active.cloned(),
        known: known.to_vec(),
        registered,
        // A fault is only worth showing while it still explains something.
        // Once we are registered, the sentence that got us here is history.
        fault: match state {
            RegistrationState::Registered | RegistrationState::NoRegistry => None,
            _ => fault.clone(),
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;

    /// A registry that records what it was asked and answers by rule.
    struct FakeRegistry {
        seen: StdMutex<Vec<(Method, String, Option<String>)>>,
        answers: StdMutex<Vec<u16>>,
        /// Ids the registry "holds", so a heartbeat can 404 honestly.
        known: StdMutex<Vec<String>>,
        unreachable: StdMutex<bool>,
    }

    impl FakeRegistry {
        fn new() -> FakeRegistry {
            FakeRegistry {
                seen: StdMutex::new(Vec::new()),
                answers: StdMutex::new(Vec::new()),
                known: StdMutex::new(Vec::new()),
                unreachable: StdMutex::new(false),
            }
        }

        fn answering(self, statuses: &[u16]) -> FakeRegistry {
            *self.answers.lock().unwrap() = statuses.to_vec();
            self
        }

        fn requests(&self) -> Vec<(Method, String, Option<String>)> {
            self.seen.lock().unwrap().clone()
        }

        fn paths(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .map(|(_, path, _)| path)
                .collect()
        }
    }

    impl HttpTransport for FakeRegistry {
        fn endpoint(&self) -> String {
            "registry.test:8235".to_string()
        }

        fn request(
            &self,
            method: Method,
            path: &str,
            json_body: Option<&str>,
        ) -> Result<HttpResponse, TransportError> {
            if *self.unreachable.lock().unwrap() {
                return Err(TransportError::Unreachable("nothing there".into()));
            }
            self.seen.lock().unwrap().push((
                method,
                path.to_string(),
                json_body.map(str::to_string),
            ));
            let scripted = {
                let mut answers = self.answers.lock().unwrap();
                (!answers.is_empty()).then(|| answers.remove(0))
            };
            if let Some(status) = scripted {
                return Ok(HttpResponse {
                    status,
                    body: r#"{"code":400,"error":"Bad Request","debug":"schema said no"}"#
                        .to_string(),
                });
            }
            if path.contains("/health/nodes/") {
                let id = path.rsplit('/').next().unwrap_or_default();
                let known = self.known.lock().unwrap().iter().any(|k| k == id);
                return Ok(HttpResponse {
                    status: if known { 200 } else { 404 },
                    body: String::new(),
                });
            }
            if method == Method::Delete {
                let id = path.rsplit('/').next().unwrap_or_default().to_string();
                let mut known = self.known.lock().unwrap();
                let had = known.iter().any(|k| *k == id);
                known.retain(|k| *k != id);
                // What the reference registry answers: 204 for one it
                // held, 404 for one it never had.
                return Ok(HttpResponse {
                    status: if had { 204 } else { 404 },
                    body: String::new(),
                });
            }
            if method == Method::Post {
                if let Some(body) = json_body {
                    let parsed: Value = serde_json::from_str(body).unwrap();
                    if let Some(id) = parsed["data"]["id"].as_str() {
                        self.known.lock().unwrap().push(id.to_string());
                    }
                }
            }
            Ok(HttpResponse {
                status: 201,
                body: String::new(),
            })
        }
    }

    fn address() -> RegistryAddress {
        RegistryAddress::typed("registry.test", 8235)
    }

    fn resource(id: &str, label: &str) -> Value {
        json!({ "id": id, "label": label, "version": "1700000000:0" })
    }

    fn set() -> ResourceSet {
        ResourceSet {
            node: resource("8a9dbdab-4715-4088-8e52-2452335e1aa8", "machine"),
            devices: vec![resource("1d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "device")],
            sources: vec![resource("2d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "source")],
            flows: vec![resource("3d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "flow")],
            senders: vec![resource("4d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "sender")],
            receivers: vec![resource("5d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "viewer")],
        }
    }

    /// The order is the whole contract: a registry may refuse a sender
    /// whose flow it has not been told about.
    #[test]
    fn resources_are_offered_parents_before_children() {
        let kinds: Vec<ResourceKind> = set().in_order().into_iter().map(|(kind, _)| kind).collect();
        assert_eq!(
            kinds,
            vec![
                ResourceKind::Node,
                ResourceKind::Device,
                ResourceKind::Source,
                ResourceKind::Flow,
                ResourceKind::Sender,
                ResourceKind::Receiver,
            ]
        );
    }

    #[test]
    fn registering_posts_every_resource_to_the_registration_api() {
        let registry = FakeRegistry::new();
        let api = RegistrationApi::with_transport(&registry, &address());
        for (kind, resource) in set().in_order() {
            api.register(kind, resource).unwrap();
        }

        let paths = registry.paths();
        assert_eq!(paths.len(), 6, "{paths:?}");
        assert!(
            paths
                .iter()
                .all(|path| path == "/x-nmos/registration/v1.3/resource"),
            "{paths:?}"
        );

        // The type travels beside the document, which is what the
        // Registration API's POST body is.
        let (_, _, body) = registry.requests().into_iter().next().unwrap();
        let parsed: Value = serde_json::from_str(&body.unwrap()).unwrap();
        assert_eq!(parsed["type"], "node");
        assert_eq!(parsed["data"]["label"], "machine");
    }

    #[test]
    fn a_created_resource_and_an_updated_one_are_both_success() {
        let registry = FakeRegistry::new().answering(&[201, 200]);
        let api = RegistrationApi::with_transport(&registry, &address());
        assert!(api.register(ResourceKind::Node, &set().node).unwrap());
        assert!(!api.register(ResourceKind::Node, &set().node).unwrap());
    }

    #[test]
    fn a_refused_document_keeps_what_the_registry_said_about_it() {
        let registry = FakeRegistry::new().answering(&[400]);
        let api = RegistrationApi::with_transport(&registry, &address());
        let error = api.register(ResourceKind::Sender, &set().node).unwrap_err();
        match &error {
            RegistrationError::Rejected {
                kind,
                status,
                detail,
                ..
            } => {
                assert_eq!(*kind, ResourceKind::Sender);
                assert_eq!(*status, 400);
                // Without this, a strict registry's complaint is invisible
                // and the node looks broken for no stated reason.
                assert!(detail.contains("schema said no"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
        // A registry that answers and refuses is alive: leaving it for
        // another one would take the same refusal along.
        assert!(!error.is_the_registrys_fault());
    }

    #[test]
    fn a_conflict_is_named_rather_than_retried_forever() {
        let registry = FakeRegistry::new().answering(&[409]);
        let api = RegistrationApi::with_transport(&registry, &address());
        let error = api.register(ResourceKind::Node, &set().node).unwrap_err();
        assert!(
            matches!(error, RegistrationError::Conflict { .. }),
            "{error:?}"
        );
        assert!(
            error.what_to_do().contains("nmos-node-state.txt"),
            "{}",
            error.what_to_do()
        );
    }

    /// A wrong manual address fails with a name in it — the acceptance
    /// criterion about the silent no-op.
    #[test]
    fn an_address_with_no_registration_api_says_so_by_name() {
        let registry = FakeRegistry::new().answering(&[404]);
        let api = RegistrationApi::with_transport(&registry, &address());
        let error = api.register(ResourceKind::Node, &set().node).unwrap_err();
        match &error {
            RegistrationError::NoSuchRegistry { endpoint, .. } => {
                assert_eq!(endpoint, "registry.test:8235");
            }
            other => panic!("{other:?}"),
        }
        // …and this one *is* worth moving on from.
        assert!(error.is_the_registrys_fault());
    }

    #[test]
    fn a_heartbeat_goes_to_the_nodes_own_health_resource() {
        let registry = FakeRegistry::new();
        let api = RegistrationApi::with_transport(&registry, &address());
        api.register(ResourceKind::Node, &set().node).unwrap();
        assert!(api.heartbeat(set().node_id().unwrap()).unwrap());
        assert_eq!(
            registry.paths().last().unwrap(),
            "/x-nmos/registration/v1.3/health/nodes/8a9dbdab-4715-4088-8e52-2452335e1aa8"
        );
    }

    /// 404 on a heartbeat is *forgotten*, not *gone*: the registry is
    /// alive and wants us to register again. Treating it as an error is
    /// how a node ends up failing over away from a perfectly good registry
    /// that simply restarted.
    #[test]
    fn a_heartbeat_for_a_node_the_registry_lost_is_not_an_error() {
        let registry = FakeRegistry::new();
        let api = RegistrationApi::with_transport(&registry, &address());
        assert!(!api
            .heartbeat("8a9dbdab-4715-4088-8e52-2452335e1aa8")
            .unwrap());
    }

    #[test]
    fn deregistering_names_the_collection_and_forgives_one_already_gone() {
        let registry = FakeRegistry::new().answering(&[204, 404]);
        let api = RegistrationApi::with_transport(&registry, &address());
        assert!(api.deregister(ResourceKind::Sender, "abc").unwrap());
        assert!(!api.deregister(ResourceKind::Sender, "abc").unwrap());
        assert_eq!(
            registry.paths()[0],
            "/x-nmos/registration/v1.3/resource/senders/abc"
        );
    }

    #[test]
    fn a_registry_that_is_not_there_is_unreachable_rather_than_a_refusal() {
        let registry = FakeRegistry::new();
        *registry.unreachable.lock().unwrap() = true;
        let api = RegistrationApi::with_transport(&registry, &address());
        let error = api.register(ResourceKind::Node, &set().node).unwrap_err();
        assert!(
            matches!(error, RegistrationError::Unreachable { .. }),
            "{error:?}"
        );
        assert!(error.is_the_registrys_fault());
    }

    // ------------------------------------------------------- the session

    /// A session on the fake registry, opened the way `open` opens one so
    /// that what follows is testing the real steps rather than a sketch of
    /// them.
    fn session_on<'a>(
        registry: &'a FakeRegistry,
        wanted: &ResourceSet,
    ) -> Session<&'a FakeRegistry> {
        let api = RegistrationApi::with_transport(registry, &address());
        let mut posted = BTreeMap::new();
        for (kind, resource) in wanted.in_order() {
            api.register(kind, resource).unwrap();
            let id = resource["id"].as_str().unwrap().to_string();
            posted.insert((kind, id), resource.clone());
        }
        Session {
            address: address(),
            api,
            node_id: wanted.node_id().unwrap().to_string(),
            posted,
            next_heartbeat: Instant::now() + HEARTBEAT_INTERVAL,
        }
    }

    /// A resource the node gained or lost reaches the registry without
    /// anything having had to announce it (ADR 0022's OBS source).
    #[test]
    fn a_resource_that_appears_or_vanishes_is_reflected_to_the_registry() {
        let registry = FakeRegistry::new();
        let mut wanted = set();
        let mut session = session_on(&registry, &wanted);
        let posted_at_first = registry.paths().len();

        // Nothing changed: nothing is sent.
        keep(&mut session, &wanted).unwrap();
        assert_eq!(
            registry.paths().len(),
            posted_at_first,
            "an unchanged set was posted again"
        );

        // A sender appears.
        wanted
            .senders
            .push(resource("6d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "obs"));
        keep(&mut session, &wanted).unwrap();
        let after_add = registry.requests();
        assert_eq!(after_add.len(), posted_at_first + 1);
        assert_eq!(after_add.last().unwrap().0, Method::Post);

        // …and goes again.
        wanted.senders.pop();
        keep(&mut session, &wanted).unwrap();
        let after_remove = registry.requests();
        assert_eq!(after_remove.last().unwrap().0, Method::Delete);
        assert!(
            after_remove
                .last()
                .unwrap()
                .1
                .ends_with("/senders/6d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34"),
            "{:?}",
            after_remove.last()
        );
    }

    /// A label edited on this machine is a document the registry has to be
    /// told about again, and only that one document.
    #[test]
    fn only_the_resource_that_changed_is_posted_again() {
        let registry = FakeRegistry::new();
        let mut wanted = set();
        let mut session = session_on(&registry, &wanted);
        let before = registry.paths().len();

        wanted.senders[0] = resource("4d3f2b5e-9c11-4a7e-8b21-0f9f6a1c2d34", "renamed");
        keep(&mut session, &wanted).unwrap();

        let sent = registry.requests();
        assert_eq!(
            sent.len(),
            before + 1,
            "more than the changed resource was posted"
        );
        let body: Value = serde_json::from_str(sent.last().unwrap().2.as_deref().unwrap()).unwrap();
        assert_eq!(body["type"], "sender");
        assert_eq!(body["data"]["label"], "renamed");
    }

    /// The registry restarted and has never heard of us. It is alive and it
    /// is the one we want, so the answer is the whole set again — *here* —
    /// rather than failing over to somebody else.
    #[test]
    fn a_forgotten_node_re_registers_with_the_same_registry() {
        let registry = FakeRegistry::new();
        let wanted = set();
        let mut session = session_on(&registry, &wanted);
        registry.known.lock().unwrap().clear();
        session.next_heartbeat = Instant::now();
        let before = registry.paths().len();

        keep(&mut session, &wanted).unwrap();

        let sent = registry.paths();
        assert!(
            sent[before].contains("/health/nodes/"),
            "the heartbeat goes first: {sent:?}"
        );
        assert_eq!(
            sent.len(),
            before + 1 + 6,
            "a forgotten node re-posts its whole set: {sent:?}"
        );
        assert_eq!(session.posted.len(), 6);
    }

    /// A clean exit takes everything off, children before parents, so a
    /// controller stops listing this machine at once instead of waiting
    /// out the registry's garbage collection.
    #[test]
    fn a_clean_exit_deregisters_children_before_parents() {
        let registry = FakeRegistry::new();
        let wanted = set();
        let session = session_on(&registry, &wanted);
        let before = registry.paths().len();

        close(&session);

        let deletes: Vec<String> = registry
            .requests()
            .into_iter()
            .skip(before)
            .map(|(method, path, _)| {
                assert_eq!(method, Method::Delete);
                path
            })
            .collect();
        assert_eq!(deletes.len(), 6, "{deletes:?}");
        assert!(deletes[0].contains("/receivers/"), "{deletes:?}");
        assert!(
            deletes.last().unwrap().contains("/nodes/"),
            "the node goes last, or the registry drops its children first: {deletes:?}"
        );
    }

    // ------------------------------------------------------- the choosing

    fn discovered(name: &str, port: u16, priority: Option<u32>) -> RegistryAddress {
        RegistryAddress {
            name: name.to_string(),
            host: "10.0.0.9".to_string(),
            port,
            api_version: ApiVersion::new(1, 3),
            priority,
            source: RegistrySource::Discovered,
        }
    }

    #[test]
    fn lower_priority_numbers_are_preferred_and_absent_means_the_spec_default() {
        let mut found = [
            discovered("backup", 8236, Some(100)),
            discovered("unstated", 8237, None),
            discovered("main", 8235, Some(10)),
        ];
        found.sort_by_key(RegistryAddress::rank);
        let order: Vec<&str> = found.iter().map(|a| a.name.as_str()).collect();
        // 10 first; the unstated one ranks as 100 and ties with the
        // passive backup, broken by name so the order does not wander
        // from one browse to the next.
        assert_eq!(order, vec!["main", "backup", "unstated"]);
    }

    #[test]
    fn a_typed_registry_wins_over_everything_discovered() {
        let config = RegistrarConfig {
            manual: Some(RegistryAddress::typed("registry.local", 8235)),
            interface: None,
        };
        let mut first_seen = BTreeMap::new();
        let chosen = candidates(&config, None, Instant::now(), &mut first_seen);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].source, RegistrySource::Manual);
        assert_eq!(chosen[0].endpoint(), "registry.local:8235");
    }

    #[test]
    fn a_registry_in_cooldown_is_passed_over_for_the_next_one() {
        let known = vec![
            discovered("main", 8235, Some(10)),
            discovered("backup", 8236, Some(20)),
        ];
        let now = Instant::now();
        let mut cooling = BTreeMap::new();
        assert_eq!(choose(&known, &cooling, now).unwrap().name, "main");

        cooling.insert("10.0.0.9:8235".to_string(), now + FAILED_COOLDOWN);
        assert_eq!(choose(&known, &cooling, now).unwrap().name, "backup");

        // …and it comes back into consideration once the cooldown expires.
        assert_eq!(
            choose(
                &known,
                &cooling,
                now + FAILED_COOLDOWN + Duration::from_secs(1)
            )
            .unwrap()
            .name,
            "main"
        );
    }

    #[test]
    fn with_nothing_discovered_and_nothing_typed_there_is_nothing_to_join() {
        assert!(choose(&[], &BTreeMap::new(), Instant::now()).is_none());
        let status = RegistrationStatus::default();
        assert_eq!(status.state, RegistrationState::NoRegistry);
        // The sentence an operator reads in the zero-config case must not
        // sound like a fault: it is the path this project started from.
        assert!(
            status.line().contains("discoverable directly"),
            "{}",
            status.line()
        );
    }

    /// A better registry appearing is not, on its own, a reason to move:
    /// it has to still be there [`PREFER_SETTLE`] later. Without this a
    /// registry that flickers drags the whole resource set back and forth.
    #[test]
    fn a_better_registry_is_only_moved_to_once_it_has_stayed() {
        let active = discovered("backup", 8236, Some(20));
        let better = discovered("main", 8235, Some(10));
        let known = vec![better.clone(), active.clone()];
        let cooling = BTreeMap::new();
        let now = Instant::now();

        // The better one turned up this instant.
        let mut first_seen = BTreeMap::new();
        first_seen.insert(better.endpoint(), now);
        first_seen.insert(active.endpoint(), now - PREFER_SETTLE);
        assert!(
            !should_leave(&active, &known, &cooling, now, &first_seen),
            "moved to a registry that had only just appeared"
        );

        let later = now + PREFER_SETTLE + Duration::from_secs(1);
        assert!(
            should_leave(&active, &known, &cooling, later, &first_seen),
            "never moved to the better registry at all"
        );
    }

    /// …and a better one that is itself in cooldown is not somewhere to
    /// move to: it is the registry that just dropped us.
    #[test]
    fn a_better_registry_still_in_cooldown_is_not_moved_to() {
        let active = discovered("backup", 8236, Some(20));
        let better = discovered("main", 8235, Some(10));
        let known = vec![better.clone(), active.clone()];
        let now = Instant::now();
        let mut first_seen = BTreeMap::new();
        first_seen.insert(better.endpoint(), now - PREFER_SETTLE * 2);
        first_seen.insert(active.endpoint(), now - PREFER_SETTLE * 2);

        let mut cooling = BTreeMap::new();
        cooling.insert(better.endpoint(), now + FAILED_COOLDOWN);
        assert!(!should_leave(&active, &known, &cooling, now, &first_seen));
    }

    #[test]
    fn a_registry_that_stops_being_advertised_is_left() {
        let active = discovered("main", 8235, Some(10));
        assert!(should_leave(
            &active,
            &[],
            &BTreeMap::new(),
            Instant::now(),
            &BTreeMap::new()
        ));
    }

    /// The registry we are on failing us is the other reason to leave —
    /// and the one that makes failover happen at all.
    #[test]
    fn a_registry_that_just_failed_us_is_left() {
        let active = discovered("main", 8235, Some(10));
        let known = vec![active.clone()];
        let now = Instant::now();
        let mut cooling = BTreeMap::new();
        cooling.insert(active.endpoint(), now + FAILED_COOLDOWN);
        assert!(should_leave(
            &active,
            &known,
            &cooling,
            now,
            &BTreeMap::new()
        ));
    }

    #[test]
    fn the_status_line_says_which_registry_and_how_it_was_found() {
        let status = RegistrationStatus {
            state: RegistrationState::Registered,
            active: Some(RegistryAddress::typed("10.0.0.9", 8010)),
            known: Vec::new(),
            registered: 6,
            fault: None,
        };
        let line = status.line();
        assert!(line.contains("10.0.0.9:8010"), "{line}");
        assert!(line.contains("configured"), "{line}");
        assert!(line.contains('6'), "{line}");

        let discovered = RegistrationStatus {
            active: Some(discovered("main", 8235, Some(10))),
            ..status
        };
        assert!(
            discovered.line().contains("discovered"),
            "{}",
            discovered.line()
        );
    }

    /// A typed address with a typo in it is the case that must never read
    /// as "this bench has no registry": that is the silent no-op, and it
    /// sends an operator looking anywhere except at what they typed. The
    /// line names the registry and the fault says what went wrong with it.
    #[test]
    fn a_registry_we_could_not_join_is_still_named() {
        let status = RegistrationStatus {
            state: RegistrationState::FailingOver,
            active: Some(RegistryAddress::typed("127.0.0.1", 1)),
            known: Vec::new(),
            registered: 0,
            fault: Some("no NMOS registry answered at 127.0.0.1:1".to_string()),
        };
        let line = status.line();
        assert!(line.contains("127.0.0.1:1"), "{line}");
        assert!(line.contains("configured"), "{line}");
        // "Lost" would be a lie about a registry we never had.
        assert!(!line.contains("Lost"), "{line}");
        assert_ne!(status.state, RegistrationState::NoRegistry);
    }

    #[test]
    fn a_registrys_complaint_is_kept_short_enough_to_show_a_person() {
        let long = "x".repeat(5000);
        let body = json!({ "code": 400, "error": "Bad Request", "debug": long }).to_string();
        let line = debug_line(&body);
        assert!(line.len() < 500, "{}", line.len());
        assert!(line.starts_with("Bad Request: "), "{line}");
        assert!(line.ends_with('…'));
    }

    #[test]
    fn a_registry_error_body_that_is_not_json_is_still_shown() {
        assert_eq!(debug_line("  <html>no</html>  "), "<html>no</html>");
    }
}
