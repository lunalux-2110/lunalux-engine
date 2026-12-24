//! The host half: attachments, leases, and the routes a client speaks.
//!
//! Everything here is a function of a request and the node. There is no
//! HTTP server and no thread, for the same reason [`lunalux_nmos_node`] has
//! neither (ADR 0018): a library that brings its own threading model makes
//! every future host inherit it, and this one is explicitly meant to be
//! re-hosted — Bench today, a daemon later, with the client never learning
//! which (ADR 0022).
//!
//! The one thing a host must know is that [`Service::respond`] **can
//! block**: the changes route is a long poll, and it parks the calling
//! thread until something happens for that client or its patience runs out.
//! That is a deliberate trade — an IS-05 "start sending now" deserves
//! prompt delivery rather than a poll interval's delay — and it is bounded
//! twice: by [`Service::max_wait`], and by a cap on how many requests may
//! be parked at once ([`DEFAULT_MAX_WAITERS`]), past which the route
//! degrades to an immediate empty answer and the client simply asks again.
//! A host sizes its worker pool for that cap and its page stays responsive
//! however many apps are listening.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{
    Node, ReceiverChange, ReceiverRegistration, SenderChange, SenderRegistration,
};

use crate::report::ReceiverReport;
use crate::wire;

/// How long an attachment lives without being heard from.
///
/// Long enough that an app busy elsewhere is not evicted mid-frame, short
/// enough that a crashed one's resources do not haunt a controller's list
/// for a noticeable time. The client renews on every call it makes, and it
/// is long-polling almost always, so in practice this only ever runs out
/// when the app has actually gone.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(30);

/// The longest a long poll is parked before it answers with nothing.
///
/// Shorter than the lease, so a parked client is never a client whose lease
/// expired while it was waiting, and short enough that a client which has
/// silently lost its connection notices.
pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(20);

/// How many long polls may be parked at once.
///
/// One per attachment, not per resource — so this is "how many LunaLux-using
/// applications are running on this machine", counted the way they attach:
/// a wall once for its tiles and once more for each output it sends, every
/// Viewer, every pattern sender, OBS. It was four, "already generous", and
/// a bench day passes that before lunch (R-52: two walls with their outputs,
/// OBS and a pattern on prawnstar). Past it the route answers immediately
/// with nothing rather than taking another of the host's threads, and a
/// client told that so soon waits before it asks again.
pub const DEFAULT_MAX_WAITERS: usize = 16;

/// What joins this machine's name to an app's words in a label:
/// `studio-mac · Program`. `lunalux_config::STREAM_NAME_SEPARATOR`'s
/// spelling, which this crate does not depend on.
const HOST_SEPARATOR: &str = " · ";

/// One answer, for a host to write back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceResponse {
    /// The HTTP status a host writes back.
    pub status: u16,
    /// The JSON body, which every answer has — including refusals, whose
    /// body is one sentence and the one flag a client branches on.
    pub body: Value,
}

impl ServiceResponse {
    fn ok(body: Value) -> Self {
        Self { status: 200, body }
    }

    /// A refusal an app caused and can do something about.
    fn refused(message: impl AsRef<str>) -> Self {
        Self {
            status: 400,
            body: wire::error_json(message.as_ref(), false),
        }
    }

    /// No host has said how to read the network, so a group cannot be
    /// suggested or checked.
    fn no_network_view() -> Self {
        Self {
            status: 503,
            body: wire::error_json(
                "This machine's host cannot see the network, so no group was checked.",
                false,
            ),
        }
    }

    /// A token that is unknown or has run out. Not an error to show a
    /// person: the client attaches again and re-registers, which is the
    /// whole of its error handling.
    fn attach_again(message: impl AsRef<str>) -> Self {
        Self {
            status: 401,
            body: wire::error_json(message.as_ref(), true),
        }
    }
}

/// Which half of the node a registered resource is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Receiver,
    Sender,
}

/// Why a resource is coming off the node (ADR 0022 addendum §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Departure {
    /// Its app said the resource is gone: forget what it was doing.
    Removed,
    /// Its app went, or put it away for now: keep what it was doing.
    Leaving,
}

/// A host's answer to "what is this sender called?", by IS-04 id.
type NameSender = dyn Fn(&str) -> Option<String> + Send + Sync;

/// [`Service::name_senders`]'s lookup, boxed so the service can hold it.
struct SenderNames(Box<NameSender>);

impl std::fmt::Debug for SenderNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SenderNames(..)")
    }
}

/// A host's answer to "what does this machine's own receiver cap say?"
/// (ADR 0035 decision 4) — asked fresh on every registration rather than
/// cached, so a link's MTU changing is reflected the next time anything
/// registers, with nothing here polling for it.
type MaxUdpProvider = dyn Fn() -> Option<u32> + Send + Sync;

/// [`Service::set_max_udp_provider`]'s lookup, boxed so the service can
/// hold it.
struct MaxUdpCap(Box<MaxUdpProvider>);

impl std::fmt::Debug for MaxUdpCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaxUdpCap(..)")
    }
}

/// [`Service::answer_groups`]'s host, boxed so the service can hold it.
struct Groups(Box<dyn crate::groups::GroupOracle>);

impl std::fmt::Debug for Groups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Groups(..)")
    }
}

/// A change waiting to be collected by the client that owns the resource.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Receiver(ReceiverChange),
    Sender(SenderChange),
}

impl Pending {
    fn key(&self) -> &str {
        match self {
            Pending::Receiver(change) => &change.key,
            Pending::Sender(change) => &change.key,
        }
    }

    fn is_same_resource(&self, other: &Pending) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other) && self.key() == other.key()
    }
}

/// One app, holding a lease, owning some of this node's resources.
#[derive(Debug)]
struct Attachment {
    token: String,
    app: String,
    /// What this app's resource keys are prefixed with in the node, so two
    /// apps — and Bench's own `viewer:`/`sender:` keys — cannot collide.
    namespace: String,
    instance: String,
    /// The app's own build, as it said at attach (N-18). `None` from an
    /// app older than the `version` line.
    version: Option<String>,
    /// The LunaLux Library build the app linked, as it said at attach
    /// (N-18) — what a host compares with its own to call an app stale.
    library: Option<String>,
    expires: Instant,
    resources: Vec<(String, Kind)>,
    /// Activations this client has not collected yet, newest per resource.
    pending: Vec<Pending>,
}

impl Attachment {
    fn owns(&self, node_key: &str) -> Option<Kind> {
        self.resources
            .iter()
            .find(|(key, _)| key == node_key)
            .map(|(_, kind)| *kind)
    }

    fn queue(&mut self, change: Pending) {
        // State, not edges (ADR 0022): two activations of the same resource
        // in one poll interval are one desired state, and the later one is
        // it. Collapsing here is what makes a slow client cheap rather than
        // a growing queue.
        self.pending
            .retain(|waiting| !waiting.is_same_resource(&change));
        self.pending.push(change);
    }
}

#[derive(Debug, Default)]
struct Inner {
    attachments: Vec<Attachment>,
    parked: usize,
    minted: u64,
}

impl Inner {
    fn find(&mut self, token: &str) -> Option<usize> {
        self.attachments
            .iter()
            .position(|attachment| attachment.token == token)
    }
}

/// This machine's node, as the apps on this machine reach it.
///
/// Held by whichever process hosts the node — [`Service::new`] takes the
/// same `Arc<Node>` the host is already serving IS-04 and IS-05 from, so a
/// resource an app registers here is a resource a controller reads there,
/// with no copy in between.
#[derive(Debug)]
pub struct Service {
    node: Arc<Node>,
    /// This machine's PTP subsystem (ADR 0030) — switched on and off
    /// beside NMOS, and reported on the `ptp` route.
    ///
    /// Always present and always idle until a host arms it, so a service
    /// built in a test has a clock subsystem that answers questions and
    /// never opens a socket.
    ptp: Arc<crate::ptp::PtpSupervisor>,
    /// The media network, for a scan with no PTP link named. The host
    /// sets it; the service never looks it up.
    media_interface: Mutex<Option<String>>,
    /// The host's latest utilization document, served as-is on the
    /// `utilization` route (TOOL-06).
    utilization: Mutex<Option<Value>>,
    /// The host's own build, told to every app that attaches (OBS-12).
    /// The host sets it; absent, the attach reply leaves it out.
    host_version: Mutex<Option<String>>,
    /// What each receiver on the node last said it is getting (N-13), by
    /// node key, with the moment it was heard — so it can be handed on
    /// aged by the time since.
    reports: Mutex<HashMap<String, (ReceiverReport, Instant)>>,
    /// The host's routing view, asked what a patched-in sender is called
    /// (MV-18). Absent, a change crosses with no name, as it always did.
    sender_names: Mutex<Option<SenderNames>>,
    /// The host's own receiver cap (ADR 0035 decision 4), asked fresh for
    /// every `register_receiver`. Absent, a receiver advertises nothing —
    /// the standard default — exactly as it did before this existed.
    max_udp_cap: Mutex<Option<MaxUdpCap>>,
    /// The host's network view, asked for a sender's group (ADR 0037).
    /// Absent, both group routes answer 503.
    groups: Mutex<Option<Groups>>,
    inner: Mutex<Inner>,
    /// Signalled whenever a parked long poll might have something to
    /// collect — a change arrived, or its attachment went away.
    changed: Condvar,
    lease: Duration,
    max_wait: Duration,
    max_waiters: usize,
}

impl Service {
    /// The service over `node`, with the shipping timings.
    pub fn new(node: Arc<Node>) -> Self {
        Self {
            node,
            ptp: Arc::new(crate::ptp::PtpSupervisor::new()),
            media_interface: Mutex::new(None),
            utilization: Mutex::new(None),
            host_version: Mutex::new(None),
            reports: Mutex::new(HashMap::new()),
            sender_names: Mutex::new(None),
            max_udp_cap: Mutex::new(None),
            groups: Mutex::new(None),
            inner: Mutex::new(Inner::default()),
            changed: Condvar::new(),
            lease: DEFAULT_LEASE,
            max_wait: DEFAULT_MAX_WAIT,
            max_waiters: DEFAULT_MAX_WAITERS,
        }
    }

    /// The same service with a shorter lease and patience, so a test can
    /// watch an attachment expire without waiting half a minute for it.
    pub fn with_timing(node: Arc<Node>, lease: Duration, max_wait: Duration) -> Self {
        Self {
            lease,
            max_wait,
            ..Self::new(node)
        }
    }

    /// How long an attachment lives unheard-from.
    pub fn lease(&self) -> Duration {
        self.lease
    }

    /// The node this service registers into — the host's own.
    pub fn node(&self) -> &Arc<Node> {
        &self.node
    }

    /// This machine's PTP subsystem, for the host that switches it on and
    /// off from the operator's settings (ADR 0030 §2).
    pub fn ptp(&self) -> &Arc<crate::ptp::PtpSupervisor> {
        &self.ptp
    }

    /// The media interface a scan falls back to when no PTP link is
    /// named, set by the host from its own settings.
    ///
    /// Held here rather than passed per call because the route has no
    /// way to know it: the service deliberately knows nothing about its
    /// host (ADR 0022), so the host tells it once.
    pub fn set_media_interface(&self, name: Option<&str>) {
        if let Ok(mut slot) = self.media_interface.lock() {
            *slot = name.map(str::to_string).filter(|n| !n.trim().is_empty());
        }
    }

    /// The host's own build — its `git describe` string, the one its
    /// status page reports — for the attach reply's `version`, so an app
    /// can show beside its own which build it attached to (OBS-12).
    ///
    /// Told once by the host, for `set_media_interface`'s reason: the
    /// service knows nothing about its host (ADR 0022).
    pub fn set_host_version(&self, version: &str) {
        if let Ok(mut slot) = self.host_version.lock() {
            *slot = Some(version.trim().to_string()).filter(|v| !v.is_empty());
        }
    }

    /// How the host names a sender by its IS-04 id — its routing view's
    /// `<node label> · <sender label>` — so an app's tile can say what the
    /// network calls what was patched into it (MV-18).
    ///
    /// Asked as each activation is handed to its app and on every
    /// `resources` resync, so the name is the view's latest. A sender the
    /// view has not seen yet crosses unnamed, and the app falls back to the
    /// stream's own description.
    pub fn name_senders(&self, names: impl Fn(&str) -> Option<String> + Send + Sync + 'static) {
        if let Ok(mut slot) = self.sender_names.lock() {
            *slot = Some(SenderNames(Box::new(names)));
        }
    }

    /// This machine's own receiver cap (ADR 0035 decision 4), told once by
    /// the host — the service knows nothing about its host's interfaces
    /// (ADR 0022's reason [`Service::set_media_interface`] gives). Called
    /// fresh on every `register_receiver`, not cached here, so a link's
    /// MTU changing needs nothing from this crate to be reflected: every
    /// LunaLux receiver on this machine (a tile, a Viewer window, an OBS
    /// source) advertises the same answer, computed once, in one place.
    pub fn set_max_udp_provider(&self, cap: impl Fn() -> Option<u32> + Send + Sync + 'static) {
        if let Ok(mut slot) = self.max_udp_cap.lock() {
            *slot = Some(MaxUdpCap(Box::new(cap)));
        }
    }

    /// Who answers "which group for this new sender?" and "who has this
    /// group?" (ADR 0037, N-29): the host, which holds the network view.
    /// The service only carries the questions; see [`crate::groups`].
    pub fn answer_groups(&self, oracle: impl crate::groups::GroupOracle + 'static) {
        if let Ok(mut slot) = self.groups.lock() {
            *slot = Some(Groups(Box::new(oracle)));
        }
    }

    fn group_suggest(&self, body: &Value) -> ServiceResponse {
        let for_sender = wire::optional_text(body, "for").unwrap_or_default();
        let count = body
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 16) as usize;
        let slot = self.groups.lock().ok();
        let Some(Groups(oracle)) = slot.as_ref().and_then(|slot| slot.as_ref()) else {
            return ServiceResponse::no_network_view();
        };
        match oracle.suggest(&for_sender, count) {
            Ok(suggestion) => ServiceResponse::ok(crate::groups::suggestion_json(&suggestion)),
            Err(why) => ServiceResponse::refused(why),
        }
    }

    fn group_check(&self, body: &Value) -> ServiceResponse {
        let for_sender = wire::optional_text(body, "for").unwrap_or_default();
        let Some(group) = wire::optional_text(body, "group")
            .and_then(|group| group.trim().parse::<std::net::SocketAddrV4>().ok())
        else {
            return ServiceResponse::refused("say which group, with its port (`group`)");
        };
        let slot = self.groups.lock().ok();
        let Some(Groups(oracle)) = slot.as_ref().and_then(|slot| slot.as_ref()) else {
            return ServiceResponse::no_network_view();
        };
        ServiceResponse::ok(crate::groups::check_json(&oracle.check(group, &for_sender)))
    }

    /// What [`Service::set_max_udp_provider`]'s host says right now, or
    /// `None` when nothing was ever told.
    fn current_max_udp_cap(&self) -> Option<u32> {
        self.max_udp_cap
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(|cap| (cap.0)()))
    }

    /// `change` with its sender named, when the host can name it.
    fn named(&self, change: &ReceiverChange) -> ReceiverChange {
        let mut change = change.clone();
        if change.sender_name.is_none() && change.receiving {
            if let (Some(id), Ok(names)) = (change.sender_id.as_deref(), self.sender_names.lock()) {
                change.sender_name = names.as_ref().and_then(|names| (names.0)(id));
            }
        }
        change
    }

    /// Replaces the document the `utilization` route serves. The host
    /// measures (once a second); the service only answers.
    pub fn publish_utilization(&self, document: Value) {
        if let Ok(mut slot) = self.utilization.lock() {
            *slot = Some(document);
        }
    }

    /// The document last published, for a host serving the same thing on
    /// its own API.
    pub fn utilization(&self) -> Option<Value> {
        self.utilization.lock().ok().and_then(|slot| slot.clone())
    }

    /// Files what one of the host's own receivers is getting (N-13) — the
    /// in-process twin of the `receiver-report` route, for a receiver the
    /// host registered on the node itself (Bench's viewer windows).
    pub fn report_receiver(&self, node_key: &str, report: ReceiverReport) {
        self.file_report(node_key.to_string(), report, Instant::now());
    }

    /// Forgets what the receiver under `node_key` last said — it has
    /// stopped listening, and what it said while it was is no longer true.
    pub fn clear_receiver_report(&self, node_key: &str) {
        self.reports_lock().remove(node_key);
    }

    /// What the receiver under `node_key` last said, aged to now. `None`
    /// when it has said nothing, which is not the same as no signal.
    pub fn receiver_report(&self, node_key: &str) -> Option<ReceiverReport> {
        let now = Instant::now();
        self.reports_lock()
            .get(node_key)
            .map(|(report, at)| report.aged(now.saturating_duration_since(*at)))
    }

    /// Every receiver that has said what it is getting, by node key, aged
    /// to now — for the host's own view of this machine (Connections, the
    /// utilization document).
    pub fn receiver_reports(&self) -> Vec<(String, ReceiverReport)> {
        let now = Instant::now();
        let mut all: Vec<(String, ReceiverReport)> = self
            .reports_lock()
            .iter()
            .map(|(key, (report, at))| {
                (key.clone(), report.aged(now.saturating_duration_since(*at)))
            })
            .collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    fn file_report(&self, node_key: String, report: ReceiverReport, at: Instant) {
        self.reports_lock().insert(node_key, (report, at));
    }

    fn reports_lock(&self) -> MutexGuard<'_, HashMap<String, (ReceiverReport, Instant)>> {
        self.reports.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn utilization_response(&self) -> ServiceResponse {
        match self.utilization() {
            Some(document) => ServiceResponse::ok(document),
            None => ServiceResponse {
                status: 503,
                body: wire::error_json("not measured yet — ask again in a second", false),
            },
        }
    }

    fn ptp_scan(&self, query: &str) -> ServiceResponse {
        let seconds = wire::query_value(query, "seconds")
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(lunalux_ptp::scan::DEFAULT_SCAN_SECONDS);
        let media = self
            .media_interface
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        match self.ptp.scan(seconds, media.as_deref()) {
            Ok(report) => ServiceResponse::ok(wire::ptp_scan_json(&report)),
            Err(problem) => ServiceResponse::refused(problem),
        }
    }

    /// Answers one request.
    ///
    /// `path` is the request's URL, query and all. **This can block** for up
    /// to [`Service::max_wait`] on the changes route; see the module docs.
    pub fn respond(&self, method: &str, path: &str, body: Option<&str>) -> ServiceResponse {
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let Some(route) = wire::route(path) else {
            return ServiceResponse {
                status: 404,
                body: wire::error_json("no such route on this machine's node service", false),
            };
        };
        let method = method.to_ascii_uppercase();
        let parsed: Value = serde_json::from_str(body.unwrap_or("")).unwrap_or(Value::Null);

        // A route that does not exist is a 404 whatever method asked for
        // it, and a route that exists asked for the wrong way is a 405.
        // Telling those apart is what lets a client — or a person with
        // `curl` — see the difference between "this service has moved on"
        // and "you typed GET".
        let known = [
            wire::ATTACH,
            wire::RECEIVER,
            wire::SENDER,
            wire::REMOVE,
            wire::RECEIVER_CLOSED,
            wire::SENDER_TRANSMITTING,
            wire::RECEIVER_REPORT,
            wire::DETACH,
            wire::CHANGES,
            wire::RESOURCES,
            wire::PTP,
            wire::PTP_SCAN,
            wire::UTILIZATION,
            wire::GROUP_SUGGEST,
            wire::GROUP_CHECK,
        ]
        .contains(&route);
        if !known {
            return ServiceResponse {
                status: 404,
                body: wire::error_json("no such route on this machine's node service", false),
            };
        }

        match (method.as_str(), route) {
            ("POST", wire::ATTACH) => self.attach(&parsed),
            ("POST", wire::RECEIVER) => self.register_receiver(&parsed),
            ("POST", wire::SENDER) => self.register_sender(&parsed),
            ("POST", wire::REMOVE) => self.remove(&parsed),
            ("POST", wire::RECEIVER_CLOSED) => self.receiver_closed(&parsed),
            ("POST", wire::SENDER_TRANSMITTING) => self.sender_transmitting(&parsed),
            ("POST", wire::RECEIVER_REPORT) => self.file_receiver_reports(&parsed),
            ("POST", wire::DETACH) => self.detach(&parsed),
            ("POST", wire::GROUP_SUGGEST) => self.group_suggest(&parsed),
            ("POST", wire::GROUP_CHECK) => self.group_check(&parsed),
            ("GET", wire::CHANGES) => self.changes(query),
            ("GET", wire::RESOURCES) => self.resources(query),
            // No token: this reports the *host's* clock rather than
            // anything an attachment owns, and a diagnostics page needs
            // it before anything has registered. See `wire::PTP`.
            ("GET", wire::PTP) => ServiceResponse::ok(wire::ptp_status_json(&self.ptp.status())),
            // ADR 0030 §9. Blocks for the length of the scan, like the
            // changes long poll above and for a shorter time.
            ("GET", wire::PTP_SCAN) => self.ptp_scan(query),
            // TOOL-06: no token, for the PTP route's reason.
            ("GET", wire::UTILIZATION) => self.utilization_response(),
            (
                _,
                wire::CHANGES | wire::RESOURCES | wire::PTP | wire::PTP_SCAN | wire::UTILIZATION,
            ) => ServiceResponse {
                status: 405,
                body: wire::error_json("read this one with GET", false),
            },
            _ => ServiceResponse {
                status: 405,
                body: wire::error_json("this one is a POST", false),
            },
        }
    }

    // ------------------------------------------------------------- routes

    fn attach(&self, body: &Value) -> ServiceResponse {
        let Some(app) = wire::text(body, "app") else {
            return ServiceResponse::refused("say which application is attaching (`app`)");
        };
        let instance = wire::optional_text(body, "instance").unwrap_or_else(|| "-".to_string());
        // Both optional: an app older than N-18 says neither, and is
        // attached exactly as before — its build is simply unknown.
        let version = wire::optional_text(body, "version").map(|v| v.trim().to_string());
        let library = wire::optional_text(body, "library").map(|v| v.trim().to_string());
        let namespace = namespace_of(&app);
        let announced = namespace.clone();

        let mut inner = self.lock();
        inner.minted += 1;
        // Unique, not secret: the trust model here is the loopback
        // interface (ADR 0020 §4 — interface binding is the security model
        // at this stage), so what a token must do is tell two attachments
        // apart across restarts, which a pid, a counter and the clock do.
        let token = format!(
            "{}-{}-{}",
            std::process::id(),
            inner.minted,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default()
        );
        let expires = Instant::now() + self.lease;
        inner.attachments.push(Attachment {
            token: token.clone(),
            app,
            namespace,
            instance,
            version,
            library,
            expires,
            resources: Vec::new(),
            pending: Vec::new(),
        });
        drop(inner);

        let mut reply = json!({
            "token": token,
            "lease_seconds": self.lease.as_secs(),
            "node_label": self.node_label(),
            // What this app's keys are prefixed with in the node, so a
            // client can read its own resources back out of an activation
            // under the key it registered rather than the node's.
            "namespace": announced,
        });
        // Left out rather than sent empty when the host never said: the
        // contract's absence is "unknown", which is what it is.
        if let Some(version) = self.host_version.lock().ok().and_then(|slot| slot.clone()) {
            reply["version"] = json!(version);
        }
        ServiceResponse::ok(reply)
    }

    fn register_receiver(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            let Some(key) = wire::text(body, "key") else {
                return ServiceResponse::refused("say which resource this is (`key`)");
            };
            if let Err(problem) = check_key(&key) {
                return ServiceResponse::refused(problem);
            }
            let node_key = format!("{}:{}", inner.attachments[index].namespace, key);
            let new_here = take_ownership(inner, index, &node_key, Kind::Receiver);

            let (bindings, note) = service.bindings_for(wire::optional_text(body, "interface"));
            // Told what it came back to when the resource is new to this
            // attachment — arriving on the node, or taken over from an
            // attachment that crashed and has not lapsed yet (MV-10: a wall
            // killed and reopened inside its lease came back with every
            // tile empty while the node still had them routed). A second
            // registration by the same attachment — a rename — is not.
            let arriving = new_here || !service.receiver_on_node(&node_key);
            let registration = ReceiverRegistration {
                key: node_key.clone(),
                label: service
                    .host_first(wire::optional_text(body, "label").unwrap_or_else(|| key.clone())),
                description: wire::optional_text(body, "description").unwrap_or_default(),
                interface_bindings: bindings.clone(),
                // OBS-10: what the app says it can decode. Absent is the
                // node's own default, `video/raw` alone.
                media_types: wire::texts(body, "media_types"),
                // ADR 0035 decision 4: what this *machine* takes, not what
                // the app says — every receiver an app registers gets the
                // same answer, computed once by the host.
                max_udp: service.current_max_udp_cap(),
            };
            match service.node.register_receiver(&registration) {
                Ok(uuid) => {
                    if arriving {
                        service.tell_what_it_came_back_to(inner, index, &node_key, Kind::Receiver);
                    }
                    ServiceResponse::ok(registered_json(&node_key, &uuid, &bindings, note))
                }
                Err(problem) => {
                    release_ownership(inner, index, &node_key);
                    ServiceResponse::refused(problem.to_string())
                }
            }
        })
    }

    fn register_sender(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            let Some(key) = wire::text(body, "key") else {
                return ServiceResponse::refused("say which resource this is (`key`)");
            };
            if let Err(problem) = check_key(&key) {
                return ServiceResponse::refused(problem);
            }
            let Some(sdp) = wire::text(body, "sdp") else {
                return ServiceResponse::refused(
                    "a sender is advertised by its stream description (`sdp`), which is what a \
                     controller reads to route from it",
                );
            };
            let node_key = format!("{}:{}", inner.attachments[index].namespace, key);
            let new_here = take_ownership(inner, index, &node_key, Kind::Sender);

            let (bindings, note) = service.bindings_for(wire::optional_text(body, "interface"));
            let arriving = new_here || !service.sender_on_node(&node_key);
            let registration = SenderRegistration {
                key: node_key.clone(),
                label: service
                    .host_first(wire::optional_text(body, "label").unwrap_or_else(|| key.clone())),
                description: wire::optional_text(body, "description").unwrap_or_default(),
                sdp,
                interface_bindings: bindings.clone(),
                controllable: wire::flag(body, "controllable"),
            };
            match service.node.register_sender(&registration) {
                Ok(uuid) => {
                    if arriving {
                        service.tell_what_it_came_back_to(inner, index, &node_key, Kind::Sender);
                    }
                    ServiceResponse::ok(registered_json(&node_key, &uuid, &bindings, note))
                }
                Err(problem) => {
                    release_ownership(inner, index, &node_key);
                    ServiceResponse::refused(problem.to_string())
                }
            }
        })
    }

    /// One resource off the node. **Removed** unless the body says
    /// `"leaving": true` (ADR 0022 addendum §3): an app whose source was
    /// deleted says nothing and its route is forgotten; an app putting a
    /// source away that it will bring back — OBS switching scene
    /// collections — says it is leaving, and the route is kept.
    fn remove(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            let Some(node_key) = service.owned_key(body, inner, index) else {
                return ServiceResponse::refused(
                    "this attachment did not register a resource under that key",
                );
            };
            let leaving = wire::flag(body, wire::LEAVING);
            let departure = if leaving {
                Departure::Leaving
            } else {
                Departure::Removed
            };
            let removed = service.forget(inner, index, &node_key, departure);
            ServiceResponse::ok(json!({ "removed": removed, "leaving": leaving }))
        })
    }

    fn receiver_closed(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            match service.owned_key(body, inner, index) {
                Some(node_key) => {
                    let changed = service.node.receiver_closed(&node_key);
                    ServiceResponse::ok(json!({ "changed": changed }))
                }
                None => ServiceResponse::refused(
                    "this attachment did not register a receiver under that key",
                ),
            }
        })
    }

    fn sender_transmitting(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            match service.owned_key(body, inner, index) {
                Some(node_key) => {
                    let on = wire::flag(body, "on");
                    let changed = service.node.sender_transmitting(&node_key, on);
                    ServiceResponse::ok(json!({ "changed": changed }))
                }
                None => ServiceResponse::refused(
                    "this attachment did not register a sender under that key",
                ),
            }
        })
    }

    /// What this attachment's receivers are getting (N-13): `{token,
    /// reports: [{key, …report}]}`, every receiver in one request. A key
    /// this attachment does not own is skipped and named, not a refusal of
    /// the rest — one tile deleted a moment ago must not cost the wall's
    /// other fifteen their second.
    fn file_receiver_reports(&self, body: &Value) -> ServiceResponse {
        self.with_attachment(body, |service, inner, index| {
            let now = Instant::now();
            let mut filed = 0usize;
            let mut not_ours = Vec::new();
            for item in body
                .get("reports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match service.owned_key(item, inner, index) {
                    Some(node_key)
                        if inner.attachments[index].owns(&node_key) == Some(Kind::Receiver) =>
                    {
                        service.file_report(node_key, crate::report::report_of(item), now);
                        filed += 1;
                    }
                    _ => not_ours.push(wire::text(item, "key").unwrap_or_default()),
                }
            }
            ServiceResponse::ok(json!({ "filed": filed, "not_ours": not_ours }))
        })
    }

    fn detach(&self, body: &Value) -> ServiceResponse {
        let Some(token) = wire::text(body, "token") else {
            return ServiceResponse::refused("say which attachment (`token`)");
        };
        let mut inner = self.lock();
        // A detach for a token that has already expired is not a failure:
        // the client asked for exactly the state it is now in.
        let Some(index) = inner.find(&token) else {
            return ServiceResponse::ok(json!({ "detached": true }));
        };
        let attachment = inner.attachments.remove(index);
        drop(inner);
        self.tear_down(&attachment);
        self.changed.notify_all();
        ServiceResponse::ok(json!({ "detached": true }))
    }

    fn changes(&self, query: &str) -> ServiceResponse {
        let Some(token) = wire::query_value(query, "token") else {
            return ServiceResponse::refused("say which attachment (`token`)");
        };
        // Capped by this host's patience, and never longer than a lease:
        // a client that parks for longer than its lease would have to be
        // renewed *for* the wait, and that is what makes a crashed one
        // linger — N-03's acceptance measured 48 s to notice a `kill -9`
        // with a 30 s lease, because the renewal had covered the poll too.
        let asked = wire::query_value(query, "wait")
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(self.max_wait)
            .min(self.max_wait)
            .min(self.lease);
        let deadline = Instant::now() + asked;

        let mut inner = self.lock();
        loop {
            let Some(index) = inner.find(token) else {
                return ServiceResponse::attach_again(
                    "this attachment is not on this machine's node service any more — attach \
                     again and register your resources",
                );
            };
            // Parked or working, a client that is listening is a client
            // that is alive. Renewed on every trip round this loop — the
            // wake as well as the entry — so a parked client cannot expire
            // underneath itself, and a client that has *stopped* polling
            // has exactly one lease left to run, not a lease and a poll.
            inner.attachments[index].expires = Instant::now() + self.lease;

            let waiting = std::mem::take(&mut inner.attachments[index].pending);
            if !waiting.is_empty() {
                return ServiceResponse::ok(changes_json(&waiting));
            }

            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || inner.parked >= self.max_waiters {
                // Either patience ran out, or this host is holding as many
                // threads as it agreed to. Both are "nothing for you";
                // the client asks again.
                return ServiceResponse::ok(changes_json(&[]));
            }

            inner.parked += 1;
            let (guard, _) = self
                .changed
                .wait_timeout(inner, left)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            inner.parked -= 1;
        }
    }

    fn resources(&self, query: &str) -> ServiceResponse {
        let Some(token) = wire::query_value(query, "token") else {
            return ServiceResponse::refused("say which attachment (`token`)");
        };
        let mut inner = self.lock();
        let Some(index) = inner.find(token) else {
            return ServiceResponse::attach_again(
                "this attachment is not on this machine's node service any more — attach again \
                 and register your resources",
            );
        };
        inner.attachments[index].expires = Instant::now() + self.lease;
        let owned: Vec<(String, Kind)> = inner.attachments[index].resources.clone();
        drop(inner);

        let receivers: Vec<Value> = self
            .node
            .receiver_states()
            .iter()
            .filter(|state| owned.iter().any(|(key, _)| *key == state.key))
            .map(|state| wire::receiver_change_json(&self.named(state)))
            .collect();
        let senders: Vec<Value> = self
            .node
            .sender_states()
            .iter()
            .filter(|state| owned.iter().any(|(key, _)| *key == state.key))
            .map(wire::sender_change_json)
            .collect();
        ServiceResponse::ok(json!({ "receivers": receivers, "senders": senders }))
    }

    // ------------------------------------------------- the host's own half

    /// Hands a receiver activation to the client that registered it.
    ///
    /// `true` means this change belonged to an attached app and the host
    /// must do nothing further about it; `false` means it is the host's
    /// own, and the host's own actions apply. That is the routing split
    /// ADR 0022 asks for, in one call.
    pub fn claim_receiver_change(&self, change: &ReceiverChange) -> bool {
        // Named before the claim takes its lock: the host's view has one
        // of its own, and the two are not worth nesting.
        let change = self.named(change);
        let key = change.key.clone();
        self.claim(&key, Kind::Receiver, || Pending::Receiver(change))
    }

    /// The sender half of [`Service::claim_receiver_change`].
    pub fn claim_sender_change(&self, change: &SenderChange) -> bool {
        self.claim(&change.key, Kind::Sender, || {
            Pending::Sender(change.clone())
        })
    }

    fn claim(&self, node_key: &str, kind: Kind, change: impl FnOnce() -> Pending) -> bool {
        let mut inner = self.lock();
        let Some(index) = inner
            .attachments
            .iter()
            .position(|attachment| attachment.owns(node_key) == Some(kind))
        else {
            return false;
        };
        inner.attachments[index].queue(change());
        drop(inner);
        self.changed.notify_all();
        true
    }

    /// Removes every attachment whose lease has run out, and says what
    /// went.
    ///
    /// A host calls this on whatever timer it already has — the same place
    /// it calls [`Node::due_activations`]. A crash and a clean quit differ
    /// only in which of the two teardown paths runs, which is the point of
    /// a lease: a killed process and a half-open socket look identical.
    pub fn sweep(&self) -> Vec<String> {
        let now = Instant::now();
        let mut inner = self.lock();
        let expired: Vec<Attachment> = {
            let mut expired = Vec::new();
            let mut index = 0;
            while index < inner.attachments.len() {
                if inner.attachments[index].expires <= now {
                    expired.push(inner.attachments.remove(index));
                } else {
                    index += 1;
                }
            }
            expired
        };
        drop(inner);

        let mut notes = Vec::new();
        for attachment in &expired {
            self.tear_down(attachment);
            notes.push(format!(
                "{} ({}) stopped renewing its lease on this machine's node service, so its {} \
                 resource(s) have been taken off the node. Their identities and their routes \
                 are kept, so the same resources come back with the same ids, routed where \
                 they were, when it returns.",
                attachment.app,
                attachment.instance,
                attachment.resources.len()
            ));
        }
        if !expired.is_empty() {
            self.changed.notify_all();
        }
        notes
    }

    /// Every attachment, for a host that wants to say who is using its
    /// node.
    pub fn attachments(&self) -> Vec<AttachmentSummary> {
        let now = Instant::now();
        self.lock()
            .attachments
            .iter()
            .map(|attachment| AttachmentSummary {
                app: attachment.app.clone(),
                instance: attachment.instance.clone(),
                version: attachment.version.clone(),
                library: attachment.library.clone(),
                resources: attachment
                    .resources
                    .iter()
                    .map(|(key, _)| key.clone())
                    .collect(),
                expires_in: attachment.expires.saturating_duration_since(now),
            })
            .collect()
    }

    // ------------------------------------------------------------ internals

    /// An app has gone — detached, or stopped renewing its lease — and its
    /// resources go with it, **as leaving** (ADR 0022 addendum §3): off
    /// the wire and off the node, with what a controller had them doing
    /// kept for when the same keys come back. A detach and a lapse are the
    /// same event here, because a quit and a crash are the same event to
    /// the operator: the app is not there, and nobody said its outputs and
    /// inputs are gone.
    fn tear_down(&self, attachment: &Attachment) {
        for (key, kind) in &attachment.resources {
            self.take_off(key, *kind, Departure::Leaving);
        }
    }

    fn forget(
        &self,
        inner: &mut Inner,
        index: usize,
        node_key: &str,
        departure: Departure,
    ) -> bool {
        let kind = inner.attachments[index].owns(node_key);
        release_ownership(inner, index, node_key);
        kind.is_some_and(|kind| self.take_off(node_key, kind, departure))
    }

    fn receiver_on_node(&self, node_key: &str) -> bool {
        self.node
            .receiver_states()
            .iter()
            .any(|state| state.key == node_key)
    }

    fn sender_on_node(&self, node_key: &str) -> bool {
        self.node
            .sender_states()
            .iter()
            .any(|state| state.key == node_key)
    }

    /// A resource has just come onto the node **already on** — the node
    /// put back what a controller had it doing when it left (N-07, N-08).
    /// Its app is told here, by the registration itself, rather than only
    /// by the change the node queues for its host.
    ///
    /// That queued change is handed to whoever asks the node anything
    /// first ([`Node::respond`] carries out what has come due before it
    /// answers), and more than one reader of the node takes it and drops
    /// it: this service's own [`Service::node_label`], and a host's page
    /// and advertiser. The first real-OBS run of N-08 lost the route that
    /// way: an OBS that had already made its one resync before its scene
    /// collection loaded was never told. The host's copy may still arrive;
    /// two of the same state collapse into one, which is what state rather
    /// than edges buys.
    fn tell_what_it_came_back_to(
        &self,
        inner: &mut Inner,
        index: usize,
        node_key: &str,
        kind: Kind,
    ) {
        let change = match kind {
            Kind::Receiver => self
                .node
                .receiver_states()
                .into_iter()
                .find(|state| state.key == node_key && state.receiving)
                .map(Pending::Receiver),
            Kind::Sender => self
                .node
                .sender_states()
                .into_iter()
                .find(|state| state.key == node_key && state.transmitting)
                .map(Pending::Sender),
        };
        if let Some(change) = change {
            inner.attachments[index].queue(change);
            self.changed.notify_all();
        }
    }

    /// Off the wire first, then off the node (ADR 0022 §5). A controller
    /// reading the moment in between sees a sender that is not sending,
    /// which is true, rather than one that is sending into a process that
    /// has gone. The first half is a *report*, not a controller's act, so
    /// it never touches what the node remembers (N-07); the second half is
    /// where leaving and removal part.
    fn take_off(&self, node_key: &str, kind: Kind, departure: Departure) -> bool {
        // A resource off the node reports nothing any more, whichever way
        // it went.
        self.clear_receiver_report(node_key);
        match kind {
            Kind::Sender => self.node.sender_transmitting(node_key, false),
            Kind::Receiver => self.node.receiver_closed(node_key),
        };
        match (kind, departure) {
            (Kind::Sender, Departure::Removed) => self.node.remove_sender(node_key),
            (Kind::Sender, Departure::Leaving) => self.node.sender_left(node_key),
            (Kind::Receiver, Departure::Removed) => self.node.remove_receiver(node_key),
            (Kind::Receiver, Departure::Leaving) => self.node.receiver_left(node_key),
        }
    }

    /// The interfaces a contributed resource may honestly claim.
    ///
    /// IS-04 requires a resource's `interface_bindings` to be interfaces
    /// the node advertises, and the node crate refuses to advertise one it
    /// has no hardware address for. So an app that names an interface this
    /// node does not advertise gets **no binding and a sentence**, rather
    /// than a binding a controller would line up with a switch port that
    /// has nothing to do with this stream.
    ///
    /// Naming none means "wherever this node is" — the same answer Bench's
    /// own viewer slots take.
    fn bindings_for(&self, asked: Option<String>) -> (Vec<String>, Option<String>) {
        let advertised = self.node.interface_names();
        let Some(asked) = asked else {
            return (advertised, None);
        };
        if advertised.contains(&asked) {
            return (vec![asked], None);
        }
        let note = if advertised.is_empty() {
            format!(
                "This machine's node advertises no interface, so this resource is registered \
                 without an interface binding. {asked} is still what the stream itself uses."
            )
        } else {
            format!(
                "This machine's node advertises {}, not {asked}, so this resource is registered \
                 without an interface binding. The stream still uses {asked}; a controller just \
                 cannot line it up with a switch port.",
                advertised.join(", ")
            )
        };
        (Vec::new(), Some(note))
    }

    /// What a controller calls an app's resource: this machine's name
    /// first, then the app's own words — `studio-mac · Viewer · Program`
    /// (N-28).
    ///
    /// Here rather than in every app, so a wall, a Viewer window and an
    /// OBS source cannot each spell it differently, and an app never has
    /// to know what its machine is called. A controller lists every node's
    /// resources in one narrow column, and the part that tells two
    /// machines' `Program` apart has to be the part it does not cut off.
    /// A label that already starts with this machine's name keeps it once.
    fn host_first(&self, label: String) -> String {
        let machine = self.node_label();
        let label = label.trim();
        if label.starts_with(&format!("{machine}{HOST_SEPARATOR}")) {
            return label.to_string();
        }
        format!("{machine}{HOST_SEPARATOR}{label}")
    }

    fn node_label(&self) -> String {
        // `read`, not `respond`: an attach has nowhere to send a scheduled
        // activation that came due, and must leave it for the host (N-09).
        let answer = self.node.read("/x-nmos/node/v1.3/self");
        serde_json::from_str::<Value>(&answer.body)
            .ok()
            .and_then(|value| {
                value
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "this machine".to_string())
    }

    /// The node key for a `key` field, but only if this attachment
    /// registered it — an app may only ever speak about its own resources.
    fn owned_key(&self, body: &Value, inner: &Inner, index: usize) -> Option<String> {
        let key = wire::text(body, "key")?;
        let node_key = format!("{}:{}", inner.attachments[index].namespace, key);
        inner.attachments[index].owns(&node_key).map(|_| node_key)
    }

    /// Runs `f` with the attachment named by the body's token, renewing its
    /// lease first — every call a client makes says it is alive.
    fn with_attachment(
        &self,
        body: &Value,
        f: impl FnOnce(&Self, &mut Inner, usize) -> ServiceResponse,
    ) -> ServiceResponse {
        let Some(token) = wire::text(body, "token") else {
            return ServiceResponse::refused("say which attachment (`token`)");
        };
        let mut inner = self.lock();
        let Some(index) = inner.find(&token) else {
            return ServiceResponse::attach_again(
                "this attachment is not on this machine's node service any more — attach again \
                 and register your resources",
            );
        };
        inner.attachments[index].expires = Instant::now() + self.lease;
        f(self, &mut inner, index)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One attached app, as a host describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSummary {
    /// What the app called itself when it attached.
    pub app: String,
    /// Which instance of it — a pid or a uuid, the app's own choice.
    pub instance: String,
    /// The app's own build, as it said at attach (N-18); `None` when it
    /// did not say.
    pub version: Option<String>,
    /// The LunaLux Library build it linked (N-18); `None` when it did not
    /// say. For an app built in this workspace it is `version` again.
    pub library: Option<String>,
    /// The node keys this app registered, prefix and all.
    pub resources: Vec<String>,
    /// How long it has left before its lease runs out, if it says nothing
    /// more.
    pub expires_in: Duration,
}

/// Gives `index` this key, taking it off any other attachment that still
/// claims it.
///
/// The case this exists for is an app that crashed and came back inside its
/// own lease: the process is new, its keys are the same, and the resources
/// must follow the live process rather than wait for a dead one's lease to
/// run out. Newest registrant wins, and the resource itself never moves —
/// same key, same identity, a restamped label.
/// Make `node_key` this attachment's, taking it from any other. Returns
/// whether it is new to this attachment — which is when the attachment has
/// to be told what the node already believes about it.
fn take_ownership(inner: &mut Inner, index: usize, node_key: &str, kind: Kind) -> bool {
    for (other, attachment) in inner.attachments.iter_mut().enumerate() {
        if other != index {
            attachment.resources.retain(|(key, _)| key != node_key);
            attachment.pending.retain(|change| change.key() != node_key);
        }
    }
    let resources = &mut inner.attachments[index].resources;
    if resources.iter().any(|(key, _)| key == node_key) {
        return false;
    }
    resources.push((node_key.to_string(), kind));
    true
}

fn release_ownership(inner: &mut Inner, index: usize, node_key: &str) {
    let attachment = &mut inner.attachments[index];
    attachment.resources.retain(|(key, _)| key != node_key);
    attachment.pending.retain(|change| change.key() != node_key);
}

fn registered_json(
    node_key: &str,
    uuid: &lunalux_nmos_node::Uuid,
    bindings: &[String],
    note: Option<String>,
) -> Value {
    let mut body = json!({
        "key": node_key,
        "uuid": uuid.to_string(),
        "interface_bindings": bindings,
    });
    if let Some(note) = note {
        body["note"] = json!(note);
    }
    body
}

fn changes_json(pending: &[Pending]) -> Value {
    let receivers: Vec<Value> = pending
        .iter()
        .filter_map(|change| match change {
            Pending::Receiver(change) => Some(wire::receiver_change_json(change)),
            Pending::Sender(_) => None,
        })
        .collect();
    let senders: Vec<Value> = pending
        .iter()
        .filter_map(|change| match change {
            Pending::Sender(change) => Some(wire::sender_change_json(change)),
            Pending::Receiver(_) => None,
        })
        .collect();
    json!({ "receivers": receivers, "senders": senders })
}

/// What an app's own resource keys are prefixed with in the node.
///
/// The prefix is the service's, not the app's: an app cannot register
/// `viewer:Program` and quietly become one of this machine's viewer slots,
/// and two apps cannot collide on a key they both thought was theirs. It is
/// derived from the app name so a person reading the identity file can see
/// whose resource a line is.
fn namespace_of(app: &str) -> String {
    let cleaned: String = app
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let short: String = trimmed.chars().take(32).collect();
    if short.is_empty() {
        "app".to_string()
    } else {
        short
    }
}

/// Keys come off a wire here, unlike Bench's own, so they are checked
/// before they can reach a file.
///
/// The node crate checks this too and would refuse — this is the same rule
/// said earlier and in words about the app's key rather than the prefixed
/// one, so an app is told what *it* passed in.
fn check_key(key: &str) -> Result<(), String> {
    if key.len() > 128 {
        return Err(format!(
            "{key:?} is too long to be a resource key: 128 characters is the limit."
        ));
    }
    if key.contains(['=', '\n', '\r', '#', ':']) {
        return Err(format!(
            "{key:?} cannot be a resource key: keys must be free of `=`, `#`, `:` and line \
             breaks, because they name a line in this node's identity file."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_node::{Identity, NodeConfig};

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=LunaLux demo\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.21.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn service() -> Service {
        Service::new(Arc::new(Node::new(
            NodeConfig {
                label: "the-brain".into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        )))
    }

    fn post(service: &Service, route: &str, body: Value) -> ServiceResponse {
        service.respond("POST", &wire::url(route, ""), Some(&body.to_string()))
    }

    fn attach(service: &Service, instance: &str) -> String {
        let answer = post(
            service,
            wire::ATTACH,
            json!({ "app": "lunalux-obs", "instance": instance }),
        );
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        assert_eq!(answer.body["namespace"], "lunalux-obs");
        answer.body["token"].as_str().expect("a token").to_string()
    }

    fn register(service: &Service, token: &str, key: &str, label: &str) -> ServiceResponse {
        post(
            service,
            wire::RECEIVER,
            json!({ "token": token, "key": key, "label": label }),
        )
    }

    fn receivers(service: &Service) -> Vec<(String, String)> {
        service
            .node
            .receiver_states()
            .into_iter()
            .map(|state| (state.key, state.label))
            .collect()
    }

    /// OBS-12: the attach reply carries the host's build when the host
    /// said it, and leaves `version` out — rather than sending it empty —
    /// when it did not.
    #[test]
    fn the_attach_reply_says_which_build_hosts_it() {
        let service = service();
        let body = json!({ "app": "lunalux-obs", "instance": "1" });
        let before = post(&service, wire::ATTACH, body.clone());
        assert_eq!(before.status, 200, "{:?}", before.body);
        assert!(before.body.get("version").is_none(), "{:?}", before.body);

        service.set_host_version("v0.3.0-144-gd6fddb4\n");
        let after = post(&service, wire::ATTACH, body);
        assert_eq!(after.body["version"], "v0.3.0-144-gd6fddb4");
    }

    /// N-18: an app says which build it is at attach, and the host reads
    /// it back per attachment. An app older than the line says nothing and
    /// is attached exactly as before, its build unknown.
    #[test]
    fn an_attachment_says_which_build_the_app_is() {
        let service = service();
        let told = post(
            &service,
            wire::ATTACH,
            json!({
                "app": "lunalux-obs",
                "instance": "1",
                "version": "v0.3.1-12-gabc1234\n",
                "library": "v0.3.1-40-gdef5678",
            }),
        );
        assert_eq!(told.status, 200, "{:?}", told.body);
        let old = post(
            &service,
            wire::ATTACH,
            json!({ "app": "lunalux-obs", "instance": "2", "version": "" }),
        );
        assert_eq!(old.status, 200, "{:?}", old.body);

        let builds: Vec<_> = service
            .attachments()
            .into_iter()
            .map(|a| (a.instance, a.version, a.library))
            .collect();
        assert_eq!(
            builds,
            vec![
                (
                    "1".to_string(),
                    Some("v0.3.1-12-gabc1234".to_string()),
                    Some("v0.3.1-40-gdef5678".to_string())
                ),
                ("2".to_string(), None, None),
            ]
        );
    }

    /// TOOL-06: the host measures, the service answers — with nothing
    /// until the host's first measurement, then with exactly what the host
    /// published, to anyone on the machine and with no token.
    #[test]
    fn utilization_is_what_the_host_last_published() {
        let service = service();
        let path = wire::url(wire::UTILIZATION, "");
        let before = service.respond("GET", &path, None);
        assert_eq!(before.status, 503, "{:?}", before.body);

        service.publish_utilization(json!({ "host": "first", "cpu": { "fraction": 0.25 } }));
        service.publish_utilization(json!({ "host": "second", "cpu": { "fraction": 0.5 } }));
        let after = service.respond("GET", &path, None);
        assert_eq!(after.status, 200, "{:?}", after.body);
        assert_eq!(after.body["host"], "second");
        assert_eq!(after.body["cpu"]["fraction"], 0.5);
        assert_eq!(service.utilization(), Some(after.body));

        assert_eq!(service.respond("POST", &path, Some("{}")).status, 405);
    }

    #[test]
    fn an_app_registers_a_receiver_and_the_node_advertises_it() {
        let service = service();
        let token = attach(&service, "1");
        let answer = register(&service, &token, "3f2a", "Camera 4");
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        assert_eq!(answer.body["key"], "lunalux-obs:3f2a");
        assert!(answer.body["uuid"].as_str().is_some());
        assert_eq!(
            receivers(&service),
            [(
                "lunalux-obs:3f2a".to_string(),
                "the-brain · Camera 4".to_string()
            )]
        );
    }

    /// N-28: the machine's name leads every app's label, put there once by
    /// the service — and kept once when an app already said it.
    #[test]
    fn the_machine_leads_every_label_once() {
        let service = service();
        let token = attach(&service, "1");
        register(&service, &token, "a", "Viewer · Program");
        register(&service, &token, "b", "the-brain · Multiview 1 · Tile 3");
        assert_eq!(
            receivers(&service),
            [
                (
                    "lunalux-obs:a".to_string(),
                    "the-brain · Viewer · Program".to_string()
                ),
                (
                    "lunalux-obs:b".to_string(),
                    "the-brain · Multiview 1 · Tile 3".to_string()
                ),
            ]
        );
    }

    /// The owner's requirement, at the service layer: *"the name of the
    /// source in OBS should enumerate in NMOS even if the user changes the
    /// source name after creation."* Same key, new label, same UUID.
    #[test]
    fn a_rename_keeps_the_identity_and_restamps_the_label() {
        let service = service();
        let token = attach(&service, "1");
        let first = register(&service, &token, "3f2a", "Camera 4");
        let renamed = register(&service, &token, "3f2a", "Camera 4 — wide");
        assert_eq!(first.body["uuid"], renamed.body["uuid"]);
        assert_eq!(
            receivers(&service),
            [(
                "lunalux-obs:3f2a".to_string(),
                "the-brain · Camera 4 — wide".to_string()
            )]
        );
    }

    /// And the same key registered by a *later* attachment — the app quit
    /// and came back — is the same resource with the same id, which is what
    /// makes a controller's route survive an OBS restart.
    #[test]
    fn the_same_key_next_launch_is_the_same_resource() {
        let service = service();
        let first = attach(&service, "1");
        let before = register(&service, &first, "3f2a", "Camera 4");
        post(&service, wire::DETACH, json!({ "token": first }));
        assert_eq!(
            receivers(&service),
            [],
            "a clean quit takes it off the node"
        );

        let second = attach(&service, "2");
        let after = register(&service, &second, "3f2a", "Camera 4");
        assert_eq!(before.body["uuid"], after.body["uuid"]);
    }

    #[test]
    fn an_expired_lease_takes_the_resources_off_the_node() {
        let service = Service::with_timing(
            Arc::new(Node::new(NodeConfig::default(), Identity::in_memory())),
            Duration::from_millis(0),
            Duration::from_millis(10),
        );
        let token = attach(&service, "1");
        let registered = register(&service, &token, "3f2a", "Camera 4");
        assert_eq!(registered.status, 200);

        let notes = service.sweep();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("lunalux-obs"), "{}", notes[0]);
        assert_eq!(receivers(&service), []);

        // …and the client learns it must start again rather than being left
        // to poll a token nothing will ever answer.
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}")),
            None,
        );
        assert_eq!(answer.status, 401);
        assert!(wire::says_attach_again(&answer.body));
    }

    /// Identity survives removal by construction (ADR 0022 §5): the same
    /// key after a crash comes back as the same resource.
    #[test]
    fn a_crash_removes_the_resource_and_keeps_its_identity() {
        let service = Service::with_timing(
            Arc::new(Node::new(NodeConfig::default(), Identity::in_memory())),
            Duration::from_millis(0),
            Duration::from_millis(10),
        );
        let first = attach(&service, "1");
        let before = register(&service, &first, "3f2a", "Camera 4");
        service.sweep();
        assert_eq!(receivers(&service), []);

        let second = attach(&service, "2");
        let after = register(&service, &second, "3f2a", "Camera 4");
        assert_eq!(before.body["uuid"], after.body["uuid"]);
    }

    #[test]
    fn an_activation_goes_to_the_app_that_registered_the_resource() {
        let service = service();
        let token = attach(&service, "1");
        register(&service, &token, "3f2a", "Camera 4");

        let change = ReceiverChange {
            key: "lunalux-obs:3f2a".into(),
            label: "Camera 4".into(),
            receiving: true,
            sdp: Some(SDP.to_string()),
            destination: Some(("239.21.10.1".into(), 5004)),
            sender_id: None,
            sender_name: None,
        };
        assert!(
            service.claim_receiver_change(&change),
            "a registered resource's change belongs to its app"
        );

        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=0")),
            None,
        );
        assert_eq!(answer.status, 200);
        let carried = answer.body["receivers"]
            .as_array()
            .expect("an array")
            .iter()
            .filter_map(wire::receiver_change_of)
            .collect::<Vec<_>>();
        assert_eq!(carried, [change]);

        // Collected once. A second poll has nothing, rather than the same
        // activation again.
        let again = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=0")),
            None,
        );
        assert_eq!(again.body["receivers"].as_array().map(Vec::len), Some(0));
    }

    /// MV-18: the app is told what the network calls the sender patched
    /// into its receiver, in the host's routing view's words, so a tile can
    /// read `BMD Unit A · SDI 1` rather than the box's bare `s=`.
    #[test]
    fn an_activation_crosses_with_the_hosts_name_for_its_sender() {
        let service = service();
        service.name_senders(|id| {
            (id == "0f7c3e1a-5b2d-4c8e-9a1f-2d3c4b5a6e7f").then(|| "BMD Unit A · SDI 1".to_string())
        });
        let token = attach(&service, "1");
        register(&service, &token, "3f2a", "Camera 4");
        let change = ReceiverChange {
            key: "lunalux-obs:3f2a".into(),
            label: "Camera 4".into(),
            receiving: true,
            sdp: Some(SDP.to_string()),
            destination: Some(("239.21.10.1".into(), 5004)),
            sender_id: Some("0f7c3e1a-5b2d-4c8e-9a1f-2d3c4b5a6e7f".into()),
            sender_name: None,
        };
        assert!(service.claim_receiver_change(&change));
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=0")),
            None,
        );
        let carried = answer.body["receivers"]
            .as_array()
            .expect("an array")
            .iter()
            .filter_map(wire::receiver_change_of)
            .collect::<Vec<_>>();
        assert_eq!(carried.len(), 1);
        assert_eq!(
            carried[0].sender_name.as_deref(),
            Some("BMD Unit A · SDI 1")
        );

        // A sender the view does not know crosses unnamed.
        let stranger = ReceiverChange {
            sender_id: Some("11111111-2222-4333-8444-555555555555".into()),
            ..change
        };
        assert!(service.claim_receiver_change(&stranger));
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=0")),
            None,
        );
        let carried = wire::receiver_change_of(&answer.body["receivers"][0]).expect("a change");
        assert_eq!(carried.sender_name, None);
    }

    /// The other half of the routing split: a change for a resource no app
    /// registered is the host's own, and the host must still act on it.
    #[test]
    fn the_hosts_own_resources_are_not_claimed() {
        let service = service();
        attach(&service, "1");
        let change = ReceiverChange {
            key: "viewer:Program".into(),
            label: "Program".into(),
            receiving: true,
            sdp: None,
            destination: None,
            sender_id: None,
            sender_name: None,
        };
        assert!(!service.claim_receiver_change(&change));
    }

    #[test]
    fn two_activations_of_one_resource_collapse_to_the_newest() {
        let service = service();
        let token = attach(&service, "1");
        register(&service, &token, "3f2a", "Camera 4");
        for receiving in [true, false] {
            service.claim_receiver_change(&ReceiverChange {
                key: "lunalux-obs:3f2a".into(),
                label: "Camera 4".into(),
                receiving,
                sdp: None,
                destination: None,
                sender_id: None,
                sender_name: None,
            });
        }
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=0")),
            None,
        );
        let carried = answer.body["receivers"].as_array().expect("an array");
        assert_eq!(carried.len(), 1, "state, not edges");
        assert_eq!(carried[0]["receiving"], false);
    }

    #[test]
    fn a_long_poll_returns_as_soon_as_something_happens() {
        let service = Arc::new(service());
        let token = attach(&service, "1");
        register(&service, &token, "3f2a", "Camera 4");

        let waking = Arc::clone(&service);
        let pusher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            waking.claim_receiver_change(&ReceiverChange {
                key: "lunalux-obs:3f2a".into(),
                label: "Camera 4".into(),
                receiving: true,
                sdp: None,
                destination: None,
                sender_id: None,
                sender_name: None,
            });
        });

        let started = Instant::now();
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=10")),
            None,
        );
        let waited = started.elapsed();
        pusher.join().unwrap();
        assert_eq!(answer.body["receivers"].as_array().map(Vec::len), Some(1));
        assert!(
            waited < Duration::from_secs(5),
            "the poll should have woken on the change, not run out its patience: {waited:?}"
        );
    }

    #[test]
    fn a_long_poll_gives_the_thread_back_when_its_patience_runs_out() {
        let service = service();
        let token = attach(&service, "1");
        let started = Instant::now();
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=1")),
            None,
        );
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body["receivers"].as_array().map(Vec::len), Some(0));
        assert!(started.elapsed() >= Duration::from_millis(900));
    }

    /// A long poll must not buy a client time it has not earned.
    ///
    /// N-03's acceptance measured this from the outside: a `kill -9` on OBS
    /// took 48 seconds to clear its resources off the node against a 30
    /// second lease, because a parked poll had been renewed for the lease
    /// *and* the poll. A crash should cost one lease and no more, so what
    /// is pinned here is that a poll which has just come back leaves
    /// exactly one lease on the clock.
    #[test]
    fn a_parked_poll_leaves_exactly_one_lease_on_the_clock() {
        let lease = Duration::from_secs(30);
        let service = Service::with_timing(
            Arc::new(Node::new(NodeConfig::default(), Identity::in_memory())),
            lease,
            Duration::from_millis(200),
        );
        let token = attach(&service, "1");

        // Asks for twenty seconds, is held for this host's two hundred
        // milliseconds, and comes back with nothing — the ordinary case.
        let answer = service.respond(
            "GET",
            &wire::url(wire::CHANGES, &format!("token={token}&wait=20")),
            None,
        );
        assert_eq!(answer.status, 200);

        let left = service.attachments()[0].expires_in;
        assert!(
            left <= lease,
            "a parked poll extended the lease past itself: {left:?} left of a {lease:?} lease"
        );
        assert!(left > lease - Duration::from_secs(1), "{left:?}");
    }

    #[test]
    fn an_app_may_only_speak_about_its_own_resources() {
        let service = service();
        let mine = attach(&service, "1");
        let theirs = attach(&service, "2");
        register(&service, &mine, "3f2a", "Camera 4");

        // Same namespace, someone else's key: refused rather than silently
        // removing a resource another process is showing.
        let answer = post(
            &service,
            wire::REMOVE,
            json!({ "token": theirs, "key": "3f2a" }),
        );
        assert_eq!(answer.status, 400, "{:?}", answer.body);
        assert_eq!(receivers(&service).len(), 1);
    }

    #[test]
    fn an_app_cannot_register_under_the_hosts_own_keys() {
        let service = service();
        let token = attach(&service, "1");
        // The namespace is the service's to apply, and a key that tries to
        // escape it is refused outright.
        let answer = register(&service, &token, "viewer:Program", "Not a viewer slot");
        assert_eq!(answer.status, 400, "{:?}", answer.body);

        // Even a plausible one lands inside the app's own namespace.
        register(&service, &token, "Program", "Program");
        assert_eq!(receivers(&service)[0].0, "lunalux-obs:Program");
    }

    #[test]
    fn a_key_that_would_corrupt_the_identity_file_is_refused() {
        let service = service();
        let token = attach(&service, "1");
        for bad in ["with = equals", "with\nnewline", "with#hash", ""] {
            let answer = register(&service, &token, bad, "x");
            assert_eq!(answer.status, 400, "{bad:?} was accepted");
        }
    }

    #[test]
    fn an_unknown_token_is_told_to_attach_again_and_nothing_else() {
        let service = service();
        let answer = register(&service, "not-a-token", "3f2a", "Camera 4");
        assert_eq!(answer.status, 401);
        assert!(wire::says_attach_again(&answer.body));
        assert_eq!(receivers(&service), []);
    }

    #[test]
    fn a_sender_is_advertised_from_its_transport_file() {
        let service = service();
        let token = attach(&service, "1");
        let answer = post(
            &service,
            wire::SENDER,
            json!({
                "token": token,
                "key": "program",
                "label": "Program",
                "sdp": SDP,
                "controllable": true,
            }),
        );
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        assert_eq!(
            service
                .node
                .sender_states()
                .iter()
                .map(|state| state.key.clone())
                .collect::<Vec<_>>(),
            ["lunalux-obs:program"]
        );

        // Off the wire first, then off the node.
        post(
            &service,
            wire::REMOVE,
            json!({ "token": token, "key": "program" }),
        );
        assert!(service.node.sender_states().is_empty());
    }

    #[test]
    fn a_sender_without_a_transport_file_is_refused_with_a_reason() {
        let service = service();
        let token = attach(&service, "1");
        let answer = post(
            &service,
            wire::SENDER,
            json!({ "token": token, "key": "program", "label": "Program" }),
        );
        assert_eq!(answer.status, 400);
        assert!(
            answer.body["error"].as_str().unwrap().contains("sdp"),
            "{:?}",
            answer.body
        );
    }

    /// A resync asks the node what it currently believes, which is what
    /// makes a dropped long poll cost a reconnect rather than a wrong
    /// state.
    #[test]
    fn resources_answers_with_what_the_node_believes_now() {
        let service = service();
        let token = attach(&service, "1");
        register(&service, &token, "3f2a", "Camera 4");
        let answer = service.respond(
            "GET",
            &wire::url(wire::RESOURCES, &format!("token={token}")),
            None,
        );
        assert_eq!(answer.status, 200);
        let receivers: Vec<ReceiverChange> = answer.body["receivers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(wire::receiver_change_of)
            .collect();
        assert_eq!(receivers.len(), 1);
        assert_eq!(receivers[0].key, "lunalux-obs:3f2a");
        assert!(!receivers[0].receiving, "nothing has been routed to it yet");
    }

    /// An interface the node cannot honestly advertise is not claimed —
    /// the lesson `Node::interface_names` records, applied to a resource
    /// that arrived over a wire.
    #[test]
    fn a_resource_never_claims_an_interface_the_node_does_not_advertise() {
        let service = service();
        let token = attach(&service, "1");
        let answer = post(
            &service,
            wire::RECEIVER,
            json!({
                "token": token,
                "key": "3f2a",
                "label": "Camera 4",
                "interface": "en5",
            }),
        );
        assert_eq!(answer.status, 200, "{:?}", answer.body);
        assert_eq!(answer.body["interface_bindings"], json!([]));
        let note = answer.body["note"].as_str().expect("a sentence about why");
        assert!(note.contains("en5"), "{note}");
    }

    #[test]
    fn an_app_name_becomes_a_namespace_that_cannot_collide() {
        assert_eq!(namespace_of("lunalux-obs"), "lunalux-obs");
        assert_eq!(namespace_of("LunaLux OBS"), "lunalux-obs");
        assert_eq!(namespace_of("../../etc"), "etc");
        assert_eq!(namespace_of(""), "app");
        assert_eq!(namespace_of("!!!"), "app");
    }
}
