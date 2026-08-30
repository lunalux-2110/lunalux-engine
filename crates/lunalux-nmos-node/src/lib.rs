//! LunaLux as an NMOS node: the IS-04 Node API over this machine's senders
//! and receivers.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-nmos.md`. Shaped by **ADR
//! 0018** (one node per machine, hosted by LunaLux Bench) and by
//! `goals/app-family.md` invariant 1, which is the reason this is a crate
//! and not a Bench feature:
//!
//! > *"The NMOS node is a library, not a Bench feature. […] The future
//! > Viewer-as-app and any per-machine daemon host the same crate;
//! > resources keep their identities when the host changes."*
//!
//! So nothing here knows what Bench is. A host hands in what only it can
//! know — the address it is serving on, the machine's interfaces, where to
//! keep the identity file — registers whatever it has on the wire, and
//! answers HTTP requests by passing them to [`Node::respond`]. Moving the
//! node from Bench to a daemon changes the host and nothing else; the
//! resources keep their UUIDs, because those live in the state file rather
//! than in either program.
//!
//! # The two halves of NMOS, and which one this is
//!
//! [`lunalux_nmos`](../lunalux_nmos/index.html) is the **client**: it asks
//! someone else's device what it has and tells it what to do. This crate is
//! the **node**: it is the one being asked. They are deliberately separate
//! crates with no dependency between them — and, as it turns out, a useful
//! cross-check on each other, since a client written against real hardware
//! reading a node written against the specification is two independent
//! readings of the same document.
//!
//! # What is here, and what is next
//!
//! Here: the IS-04 v1.3 Node API, a registry of senders with their flows
//! and sources, identities that survive a restart, and the `ver_*` counters
//! an advertiser will publish.
//!
//! Not here, on purpose:
//!
//! - **Advertising this node over mDNS** — M6-03, which owns the dependency
//!   decision for DNS-SD. Everything an advertiser needs is exposed:
//!   [`Node::port`], [`Node::api_versions`] and [`Node::counters`].
//! - **Receivers and IS-05** — M6-04. `receivers/` answers with an empty
//!   list, which is true.
//! - **Registering with a registry** — M6-06. This node can be found and
//!   read; it does not yet go and tell anyone it exists.
//!
//! # Hosting one
//!
//! ```no_run
//! use lunalux_nmos_node::{Identity, Node, NodeConfig, NodeInterface, SenderRegistration};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let node = Node::new(
//!     NodeConfig {
//!         label: "Studio Mac".to_string(),
//!         host: "10.0.0.5".to_string(),
//!         port: 7811,
//!         interfaces: vec![NodeInterface::from_mac("en7", [0x7c, 0x2e, 0x0d, 0x1b, 0xa4, 0x74])],
//!         ..NodeConfig::default()
//!     },
//!     Identity::open("/tmp/nmos-node-state.txt"),
//! );
//!
//! // While a sender is on the wire, it is one of this node's senders.
//! node.register_sender(&SenderRegistration {
//!     key: "demo".to_string(),
//!     label: "Colour bars".to_string(),
//!     description: "1920x1080@60".to_string(),
//!     sdp: std::fs::read_to_string("pattern.sdp")?,
//!     interface_bindings: vec!["en7".to_string()],
//! })?;
//!
//! // …and when it stops, it is not.
//! node.remove_sender("demo");
//!
//! // Every HTTP request the host receives comes here.
//! let answer = node.respond("GET", "/x-nmos/node/v1.3/senders");
//! assert_eq!(answer.status, 200);
//! # Ok(())
//! # }
//! ```

mod api;
mod error;
mod identity;
mod registry;
mod resource;
mod uuid;
mod version;

use std::sync::{Mutex, PoisonError};

pub use api::ApiResponse;
pub use error::NodeError;
pub use identity::{Identity, STATE_FILE_NAME};
pub use resource::{
    Component, NodeConfig, NodeInterface, SenderRegistration, VideoFlowFormat, API_VERSION,
};
pub use uuid::Uuid;
pub use version::{Counters, ResourceVersion};

use registry::NodeRegistry;

/// One NMOS node: this machine, and everything on it worth advertising.
///
/// Shareable across a host's threads (`Arc<Node>`): the HTTP threads read
/// it while whatever owns the senders registers and removes them. The lock
/// is only ever held for the length of one answer or one registration —
/// this is control plane, where clarity beats micro-optimization
/// (`conventions.md`), and nothing slow happens under it.
#[derive(Debug)]
pub struct Node {
    registry: Mutex<NodeRegistry>,
    port: u16,
}

impl Node {
    /// Builds the node described by `config`, giving its resources the
    /// identities `identity` remembers.
    pub fn new(config: NodeConfig, identity: Identity) -> Self {
        let port = config.port;
        Self {
            registry: Mutex::new(NodeRegistry::new(config, identity)),
            port,
        }
    }

    /// Answers one Node API request. `method` and `path` come straight off
    /// the host's HTTP server; every header the answer needs is in the
    /// [`ApiResponse`].
    pub fn respond(&self, method: &str, path: &str) -> ApiResponse {
        api::respond(&self.lock(), method, path)
    }

    /// Advertises a sender, or updates the one already registered under
    /// this key. Returns its id — the same id on every launch.
    ///
    /// Registering an unchanged sender again is free and silent: no
    /// version is restamped and no counter moves, so a host may safely call
    /// this on a timer.
    pub fn register_sender(&self, registration: &SenderRegistration) -> Result<Uuid, NodeError> {
        self.lock().register_sender(registration)
    }

    /// Stops advertising the sender registered under `key`. `false` if
    /// there was none. Its identity is kept, so registering the same key
    /// again brings back the same sender rather than a new one.
    pub fn remove_sender(&self, key: &str) -> bool {
        self.lock().remove_sender(key)
    }

    /// The `ver_*` change counters, for whatever advertises this node
    /// (M6-03). A controller compares them against the last values it saw
    /// to learn that something changed without re-reading the API.
    pub fn counters(&self) -> Counters {
        self.lock().counters()
    }

    /// The interfaces this node advertises, by name.
    ///
    /// This is what a sender's `interface_bindings` must be drawn from, and
    /// the reason it is asked of the node rather than worked out again by
    /// the host: IS-04 requires a sender to bind to interfaces the node
    /// lists, and a host that filters its own interface list a second time
    /// can filter it differently. It did — a loopback interface has no
    /// hardware address, so the node cannot advertise it, and a sender
    /// bound to `lo0` by name pointed at an interface that was not there.
    pub fn interface_names(&self) -> Vec<String> {
        self.lock().interface_names()
    }

    /// The IS-04 versions this node actually serves — what an
    /// advertisement's `api_ver` should say.
    pub fn api_versions(&self) -> &'static [&'static str] {
        &[API_VERSION]
    }

    /// The port the host said it is serving on, for the same advertiser.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Anything that went wrong reading or writing the identity file. Each
    /// one means this node's resources may come back with different ids
    /// after a restart, so a host should put them somewhere a person will
    /// see them rather than swallowing them.
    pub fn identity_warnings(&self) -> Vec<String> {
        self.lock().identity_warnings()
    }

    /// The registry, recovering rather than panicking if a previous holder
    /// panicked: a poisoned lock here would take out a node that is still
    /// perfectly able to answer, and the state behind it is a plain
    /// collection with no invariant a panic could have left half-applied.
    fn lock(&self) -> std::sync::MutexGuard<'_, NodeRegistry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
