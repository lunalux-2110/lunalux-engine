//! An IS-04 registry: the Registration and Query APIs, over a store of
//! resources **any conformant node** may register.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-nmos.md` (which scopes the
//! *node* crates); this one is built by N-05 under **ADR 0021** — *NMOS
//! registry strategy: registry-agnostic, never cornered*. That ADR names
//! three deployment situations, and this crate is the second:
//!
//! 1. peer-to-peer, no registry — what LunaLux does today, and the floor;
//! 2. **we run the registry** — a self-contained deployment with no house
//!    infrastructure. This;
//! 3. a third party runs the registry — our node registers with theirs,
//!    which is `lunalux-nmos`'s side of the same line.
//!
//! # The constraint this was built under
//!
//! > *"If we ship a registry, it is spec-compliant too — any conformant
//! > node or controller works with it, not just LunaLux's. The node and
//! > the registry are decoupled by the standard."* — ADR 0021
//!
//! So this crate does not depend on `lunalux-nmos-node` or on
//! `lunalux-nmos`, and it never will: a registry that only serves LunaLux
//! nodes is a matched pair that has drifted from the specification without
//! anyone noticing. It was developed against a third-party node
//! (`nmos-cpp`) and the AMWA NMOS Testing tool's IS-04 Registry suite, and
//! those, not our own node, are what say whether it works.
//!
//! # Hosting one
//!
//! Like the node crate, this **answers requests and does not accept
//! them** — no server, no threads, no runtime. A host reads a method, a
//! path and a body off whatever HTTP server it already has, calls
//! [`Registry::respond`], and writes back the [`ApiResponse`]. LunaLux
//! Bench hosts it today; a daemon can host the same crate later, and
//! nothing here would notice.
//!
//! ```
//! use lunalux_nmos_registry::{ApiRequest, Registry, RegistryConfig};
//!
//! let registry = Registry::new(RegistryConfig {
//!     label: "LunaLux Registry".to_string(),
//!     ..RegistryConfig::default()
//! });
//!
//! let answer = registry.respond(&ApiRequest {
//!     method: "GET",
//!     url: "/x-nmos/query/v1.3/nodes",
//!     body: None,
//!     host: "10.0.0.5:8235",
//! });
//! assert_eq!(answer.status, 200);
//! assert_eq!(answer.body, "[]");
//! ```
//!
//! # What is here
//!
//! - The **Registration API** ([`registration`]): register, update,
//!   unregister, and the node heartbeat, with the health and
//!   garbage-collection that make a registry's contents true.
//! - The **Query API** ([`query`]) as REST: the six collections and the
//!   single resource under each, with basic filters and IS-04 paging.
//! - A **browser view** ([`Registry::page`]) of what is currently
//!   registered, for the person who turned the registry on.
//! - The DNS-SD facts a host needs to advertise it
//!   ([`Registry::txt_records`], [`REGISTRATION_SERVICE`],
//!   [`QUERY_SERVICE`]).
//!
//! # What is not, on purpose
//!
//! - **Query WebSocket subscriptions** — the push channel. Scoped out of
//!   N-05 and named rather than forgotten: a controller reads the REST
//!   Query API instead, and the `subscriptions/` path answers 501. This is
//!   the first thing to build next if a controller needs to be told about
//!   a change rather than find it.
//! - **IS-04 authorization and HTTPS** (ADR 0020 §4: the registry is bound
//!   to one named interface, and that binding is LunaLux's whole security
//!   model at this stage — an accepted risk, recorded as one).
//! - **Distribution.** One registry, in one process, holding its resources
//!   in memory. A registry that comes back empty after a restart is
//!   correct: every node re-registers within a heartbeat interval, which
//!   is precisely what heartbeats are for.

#![deny(missing_docs)]

mod api;
mod page;
pub mod query;
pub mod registration;
mod store;
mod timestamp;
mod validate;

use std::sync::{Mutex, PoisonError};

pub use api::{ApiRequest, ApiResponse};
pub use store::Kind;
pub use timestamp::Timestamp;

use store::Store;

/// The DNS-SD service type an IS-04 **v1.3** registry advertises its
/// Registration API as.
///
/// v1.3 renamed it. A node written against v1.2 or earlier browses for
/// [`LEGACY_REGISTRATION_SERVICE`] and would never see this one, so a host
/// advertises **both** and the same registry answers either.
pub const REGISTRATION_SERVICE: &str = "_nmos-register._tcp";

/// What the Registration API was called before IS-04 v1.3, and what nodes
/// older than v1.3 still browse for.
pub const LEGACY_REGISTRATION_SERVICE: &str = "_nmos-registration._tcp";

/// The DNS-SD service type the Query API is advertised as. Unchanged
/// across every version of IS-04.
pub const QUERY_SERVICE: &str = "_nmos-query._tcp";

/// How long a node may go without heartbeating before it is removed.
///
/// IS-04's own reference value. A node is expected to heartbeat every 5
/// seconds, so 12 tolerates two missed beats and a slow network without
/// tolerating a node that has actually gone.
pub const DEFAULT_EXPIRY_SECONDS: u64 = 12;

/// The advertised priority of a registry that has not been given one.
///
/// IS-04 reads `pri` low-number-first, and reserves 100 and above for
/// passive backups that nodes will not choose while anything else is
/// there. 10 says "this is a real registry, and not the most important one
/// on the network if something else is" — the right thing for a registry
/// somebody switched on because the plant had none.
pub const DEFAULT_PRIORITY: u16 = 10;

/// What a host tells the registry about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryConfig {
    /// The name this registry is advertised and shown under.
    pub label: String,
    /// Seconds without a heartbeat after which a node and everything it
    /// registered are removed.
    pub expiry_seconds: u64,
    /// The DNS-SD `pri` value. Lower is preferred; 100 and above is a
    /// passive backup.
    pub priority: u16,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        RegistryConfig {
            label: "LunaLux Registry".to_string(),
            expiry_seconds: DEFAULT_EXPIRY_SECONDS,
            priority: DEFAULT_PRIORITY,
        }
    }
}

/// A registry: everything registered, and the two APIs over it.
#[derive(Debug)]
pub struct Registry {
    store: Mutex<Store>,
    config: RegistryConfig,
}

impl Registry {
    /// An empty registry.
    pub fn new(config: RegistryConfig) -> Registry {
        Registry {
            store: Mutex::new(Store::new()),
            config,
        }
    }

    /// What this registry was told about itself.
    pub fn config(&self) -> &RegistryConfig {
        &self.config
    }

    /// Answers one request.
    ///
    /// **Garbage is collected first, on every request.** A registry whose
    /// expiry ran while nothing was asking would otherwise answer with a
    /// node that is already gone, and the whole value of heartbeating is
    /// that what a controller reads is true at the moment it reads it. A
    /// host with a spare thread may also call [`Registry::collect_garbage`]
    /// on a timer so that the browser view keeps up without anybody
    /// refreshing it; neither is required for correctness.
    pub fn respond(&self, request: &ApiRequest<'_>) -> ApiResponse {
        let mut store = self.locked();
        store.collect_garbage(self.config.expiry_seconds);

        let (path, query) = match request.url.split_once('?') {
            Some((path, query)) => (path, query),
            None => (request.url, ""),
        };
        let path = path.trim_end_matches('/');

        if let Some(rest) = path.strip_prefix(registration::PREFIX) {
            if rest.is_empty() || rest.starts_with('/') {
                return registration::respond(&mut store, request, rest);
            }
        }
        if let Some(rest) = path.strip_prefix(query::PREFIX) {
            if rest.is_empty() || rest.starts_with('/') {
                let rest = if query.is_empty() {
                    rest.to_string()
                } else {
                    format!("{rest}?{query}")
                };
                return query::respond(&store, request, &rest);
            }
        }

        match path {
            // The browser view: what a person gets for typing the
            // registry's address into a browser. Machines read the
            // versioned paths below it.
            "" => ApiResponse::new(200, api::HTML, page::render(&self.snapshot_of(&store))),
            "/x-nmos" => ApiResponse::json(&serde_json::json!(["query/", "registration/"])),
            "/x-nmos/registration" | "/x-nmos/query" => {
                ApiResponse::json(&serde_json::json!([format!(
                    "{}/",
                    registration::API_VERSION
                )]))
            }
            _ => ApiResponse::not_found(format!("this registry has nothing at {path}")),
        }
    }

    /// Removes every node whose heartbeats have lapsed, and reports their
    /// ids. Answering a request does this too; a host calls it directly
    /// only to keep a display current while nobody is asking.
    pub fn collect_garbage(&self) -> Vec<String> {
        self.locked().collect_garbage(self.config.expiry_seconds)
    }

    /// What is registered right now.
    pub fn snapshot(&self) -> Snapshot {
        let mut store = self.locked();
        store.collect_garbage(self.config.expiry_seconds);
        self.snapshot_of(&store)
    }

    /// The browser view of [`Registry::snapshot`], as a whole HTML page.
    pub fn page(&self) -> String {
        page::render(&self.snapshot())
    }

    /// The DNS-SD TXT record a host publishes for both service types.
    ///
    /// The keys IS-04 v1.3 requires of a registry: its priority, the API
    /// versions it serves, the protocol they are served over, and whether
    /// they are authorized. A host turns these into whatever its DNS-SD
    /// library wants.
    pub fn txt_records(&self) -> Vec<(&'static str, String)> {
        vec![
            ("pri", self.config.priority.to_string()),
            ("api_ver", registration::API_VERSION.to_string()),
            ("api_proto", "http".to_string()),
            // BCP-003-01 authorization is a v1 non-goal, and saying so is
            // more useful to a node than leaving the key out.
            ("api_auth", "false".to_string()),
        ]
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot_of(&self, store: &Store) -> Snapshot {
        let now = Timestamp::now().seconds();
        let mut nodes: Vec<RegisteredNode> = store
            .list(Kind::Node)
            .into_iter()
            .map(|entry| {
                let id = entry.data["id"].as_str().unwrap_or_default().to_string();
                let since = store
                    .health(&id)
                    .map(|health| now.saturating_sub(health))
                    .unwrap_or_default();
                let mut resources: Vec<RegisteredResource> = store
                    .all()
                    .filter(|(other, held)| held.node_id == id && *other != id)
                    .map(|(other, held)| RegisteredResource {
                        kind: held.kind,
                        id: other.to_string(),
                        label: text(&held.data, "label"),
                    })
                    .collect();
                resources.sort_by(|a, b| (a.kind, &a.label).cmp(&(b.kind, &b.label)));
                RegisteredNode {
                    id,
                    label: text(&entry.data, "label"),
                    href: text(&entry.data, "href"),
                    hostname: text(&entry.data, "hostname"),
                    seconds_since_heartbeat: since,
                    seconds_until_removal: self.config.expiry_seconds.saturating_sub(since),
                    resources,
                }
            })
            .collect();
        nodes.sort_by(|a, b| a.label.cmp(&b.label));
        Snapshot {
            label: self.config.label.clone(),
            expiry_seconds: self.config.expiry_seconds,
            counts: store.counts(),
            nodes,
        }
    }
}

fn text(data: &serde_json::Value, attribute: &str) -> String {
    data.get(attribute)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// What a registry is holding, arranged the way a person reads it: by
/// node, because a node is the thing that arrives and leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The registry's own name.
    pub label: String,
    /// Seconds a node may go without heartbeating before it is removed.
    pub expiry_seconds: u64,
    /// How many of each resource type are registered.
    pub counts: [(Kind, usize); 6],
    /// Every registered node, by label.
    pub nodes: Vec<RegisteredNode>,
}

/// One registered node and everything it registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredNode {
    /// Its UUID.
    pub id: String,
    /// The name it gave itself.
    pub label: String,
    /// Where its own Node API is.
    pub href: String,
    /// The hostname it published, if any.
    pub hostname: String,
    /// How long ago it last heartbeated.
    pub seconds_since_heartbeat: u64,
    /// How long it has left before it is collected — the number that
    /// makes a registry's contents legible, because it is the difference
    /// between "here" and "still listed".
    pub seconds_until_removal: u64,
    /// Its devices, sources, flows, senders and receivers.
    pub resources: Vec<RegisteredResource>,
}

/// One resource under a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredResource {
    /// What it is.
    pub kind: Kind,
    /// Its UUID.
    pub id: String,
    /// The name it gave itself.
    pub label: String,
}
