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
//! - **Registering with a registry** — M6-06. This node can be found and
//!   read; it does not yet go and tell anyone it exists.
//!
//! # Receivers, and the one thing a host has to do
//!
//! A receiver here is a **standing destination** — ADR 0018's viewer
//! window, which may not be open yet. A host declares its receivers with
//! [`Node::register_receiver`] and then does exactly one thing: whenever
//! [`Node::respond`] or [`Node::due_activations`] hands back a
//! [`ReceiverChange`], it opens, retargets or closes whatever shows the
//! stream. If it cannot — a controller staged transport parameters with no
//! stream description, say, which is enough to join a group and not enough
//! to decode a picture — it says so with [`Node::receiver_closed`], and the
//! receiver goes back to not receiving rather than claiming to.
//!
//! # Hosting one
//!
//! ```no_run
//! use lunalux_nmos_node::{
//!     Identity, Node, NodeConfig, NodeInterface, ReceiverRegistration, SenderRegistration,
//! };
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
//!     // Started by whatever generates its pictures, not by a controller.
//!     controllable: false,
//! })?;
//!
//! // …and when it stops, it is not.
//! node.remove_sender("demo");
//!
//! // Somewhere on this machine a stream can be routed *to*. Unlike a
//! // sender, this stays whether or not anything is using it.
//! node.register_receiver(&ReceiverRegistration {
//!     key: "viewer-1".to_string(),
//!     label: "Viewer 1".to_string(),
//!     description: "A window on this machine".to_string(),
//!     interface_bindings: vec!["en7".to_string()],
//!     media_types: Vec::new(),
//!     max_udp: None,
//! })?;
//!
//! // Every HTTP request the host receives comes here. An IS-05 activation
//! // produces a change — and so may any request, because a scheduled one
//! // that has come due is carried out first. The host carries out each.
//! let answer = node.respond("GET", "/x-nmos/node/v1.3/senders", None);
//! assert_eq!(answer.response.status, 200);
//! for change in &answer.changes {
//!     println!("{} is {}", change.label, if change.receiving { "on" } else { "off" });
//! }
//!
//! // The host's own look at its node — for a registry, a label — carries
//! // out nothing, so it has nothing to hand on.
//! let senders = node.read("/x-nmos/node/v1.3/senders");
//! assert_eq!(senders.status, 200);
//! # Ok(())
//! # }
//! ```

mod api;
mod connection;
mod error;
mod identity;
mod is05;
mod memory;
mod registry;
mod resource;
mod uuid;
mod version;

use std::sync::{Mutex, PoisonError};

pub use api::ApiResponse;
pub use error::NodeError;
pub use identity::{Identity, STATE_FILE_NAME};
pub use is05::{ReceiverChange, SenderChange};
pub use resource::{
    AudioFlowFormat, CodedVideoFlowFormat, Component, FlowFormat, NodeConfig, NodeInterface,
    NodeService, ReceiverRegistration, SenderRegistration, VideoFlowFormat, API_VERSION,
    CONNECTION_API_VERSION,
};
pub use uuid::Uuid;
pub use version::{Counters, ResourceVersion};

use registry::NodeRegistry;

/// One answer, and whatever the host has to do because of it.
///
/// Almost every request produces no changes at all — the two APIs are
/// overwhelmingly read — so a host's loop is "write the response, then walk
/// a list that is usually empty".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeAnswer {
    pub response: ApiResponse,
    /// Receivers whose state just changed, in the order they changed.
    pub changes: Vec<ReceiverChange>,
    /// Senders a controller just started or stopped, in the order it did.
    /// A host must carry each one out — that is what makes routing start a
    /// source (M6-07).
    pub sender_changes: Vec<SenderChange>,
}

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

    /// Answers one request against either API this node serves.
    ///
    /// `method`, `path` and `body` come straight off the host's HTTP
    /// server; every header the answer needs is in the [`ApiResponse`].
    /// `body` may be `None` for the reads that make up almost all of this —
    /// it is only ever read by an IS-05 PATCH or POST.
    ///
    /// **A host must carry out every [`ReceiverChange`] in the answer.**
    /// The node has already recorded the change by the time this returns,
    /// because a controller's next read has to see it; a host that cannot
    /// do its half says so with [`Node::receiver_closed`].
    ///
    /// That includes a GET: a scheduled activation that has come due is
    /// carried out for whoever asks first. So this is for requests that
    /// arrive at the host — a controller's. A read the host makes of its
    /// own node, which has nowhere to send a change, is [`Node::read`].
    pub fn respond(&self, method: &str, path: &str, body: Option<&str>) -> NodeAnswer {
        // A scheduled activation whose moment has passed happens *before*
        // this request is answered, so a controller that asks what a
        // receiver is doing never reads a stale answer it caused itself.
        // The host's timer ([`Node::due_activations`]) is the backstop for
        // when nobody is asking.
        let mut changes = self.due_activations();
        let mut sender_changes = self.due_sender_activations();
        if is05::owns(path) {
            let (response, produced, senders) =
                is05::respond(&mut self.lock(), method, path, body).changes();
            changes.extend(produced);
            sender_changes.extend(senders);
            return NodeAnswer {
                response,
                changes,
                sender_changes,
            };
        }
        NodeAnswer {
            response: api::respond(&self.lock(), method, path),
            changes,
            sender_changes,
        }
    }

    /// Answers a GET against either API **without carrying out anything
    /// that has come due**.
    ///
    /// For a host reading its own node — the documents it registers with
    /// a registry, the label it tells an app. [`Node::respond`] hands a
    /// due activation to whichever caller asks first, and a caller like
    /// that has no use for one: it dropped it, and the node said routed
    /// while nothing was (N-09). Here nothing is carried out, so the
    /// host's timer ([`Node::due_activations`]) or the next controller
    /// request is what does it, and the host acts on it there.
    ///
    /// What comes back can be a moment behind an activation that is due
    /// and not yet carried out. That is the state the host is in, too.
    pub fn read(&self, path: &str) -> ApiResponse {
        if is05::owns(path) {
            let (response, changes, senders) =
                is05::respond(&mut self.lock(), "GET", path, None).changes();
            debug_assert!(
                changes.is_empty() && senders.is_empty(),
                "a GET of {path} changed something"
            );
            return response;
        }
        api::respond(&self.lock(), "GET", path)
    }

    /// Declares a receiver, or updates the one already under this key.
    ///
    /// Safe to call on every launch: a receiver that has not changed keeps
    /// its version and its counter, and one that is currently carrying a
    /// stream keeps carrying it.
    pub fn register_receiver(
        &self,
        registration: &ReceiverRegistration,
    ) -> Result<Uuid, NodeError> {
        self.lock().register_receiver(registration)
    }

    /// Stops advertising the receiver registered under `key`. `false` if
    /// there was none.
    ///
    /// This is a **reshape of what the machine offers**, not a window
    /// closing: use [`Node::receiver_closed`] for the latter, which leaves
    /// the destination standing. A host calls this when the operator has
    /// said this machine no longer has that destination at all — LunaLux
    /// Bench does it when a viewer slot is renamed or deleted in Settings
    /// — and the resource goes away rather than lingering as something a
    /// controller could still route to and get nothing from.
    ///
    /// The receiver's identity is kept, so the same key declared again
    /// later is the same resource, with the UUID a controller already has.
    pub fn remove_receiver(&self, key: &str) -> bool {
        self.lock().remove_receiver(key)
    }

    /// Stops advertising the receiver registered under `key` because the
    /// **application** that registered it has gone — it quit, it crashed,
    /// its lease ran out — rather than because anyone said the destination
    /// is gone. `false` if there was none.
    ///
    /// ADR 0022 addendum §3: a client leaving does not change what is on
    /// air. The receiver comes off the node exactly as
    /// [`Node::remove_receiver`] takes it, but what a controller had it
    /// receiving is kept; when the same key is registered again it is
    /// routed there again, through the same path a restart of the host
    /// takes (N-07). Only [`Node::remove_receiver`] forgets.
    pub fn receiver_left(&self, key: &str) -> bool {
        self.lock().receiver_left(key)
    }

    /// Records that a receiver has stopped receiving without a controller
    /// having asked — the viewer window was closed by hand, or the host
    /// could not open one at all.
    ///
    /// The receiver stays; only its `master_enable` goes false (ADR 0018:
    /// "closing the window sets the receiver inactive rather than deleting
    /// it"). `false` if that receiver was not receiving anyway, so a host
    /// may call this whenever it notices a window has gone.
    pub fn receiver_closed(&self, key: &str) -> bool {
        self.lock().deactivate(key)
    }

    /// Carries out any scheduled activation whose moment has come — and
    /// hands over any route put back after a restart of the host.
    ///
    /// N-07 (ADR 0022 addendum §2): a receiver a controller had routed
    /// when the host last stopped is routed again the moment its key is
    /// registered again, and the change it needs arrives here, once, like
    /// any activation coming due — so a host carries it out with the code
    /// it already has, and an app's client collects it the way it collects
    /// a controller's. What is remembered, and why only a controller's
    /// activations are, is in the crate's `memory` module.
    ///
    /// A host calls this on whatever timer it already has. It is here
    /// rather than on a thread inside the crate for the same reason there
    /// is no HTTP server in here (ADR 0018): a library that spawns threads
    /// makes every future host inherit its threading model.
    pub fn due_activations(&self) -> Vec<ReceiverChange> {
        let mut registry = self.lock();
        registry.tend_memory();
        // First, anything put back on a controller's behalf when its
        // resource came back after a restart of the host (N-07) — carried
        // out by the host exactly like an activation coming due.
        let mut changes = std::mem::take(&mut registry.restored);
        let now = version::ResourceVersion::now();
        let due: Vec<usize> = registry
            .receivers
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.staged.activation.is_due(now))
            .map(|(index, _)| index)
            .collect();
        changes.extend(due.into_iter().map(|index| {
            let active = registry.activate(index, now);
            is05::change_for(&registry, index, &active)
        }));
        changes
    }

    /// What every receiver on this node is doing, for a host that wants to
    /// show it — Bench's own panel lists its receivers beside everyone
    /// else's.
    pub fn receiver_states(&self) -> Vec<ReceiverChange> {
        let registry = self.lock();
        (0..registry.receivers.len())
            .map(|index| {
                let active = registry.receivers[index].active.clone();
                is05::change_for(&registry, index, &active)
            })
            .collect()
    }

    /// The id a controller knows the receiver under `key` by, while it is
    /// on the node. `None` for a key with no receiver registered.
    ///
    /// What lets a host line up something it knows by key — a receiver's
    /// own report of what it is getting (N-13) — with a destination a
    /// controller lists by id.
    pub fn receiver_id(&self, key: &str) -> Option<Uuid> {
        self.lock()
            .receivers
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.receiver.core.id)
    }

    /// Every sender on the node, as the key its host registered it under
    /// and the id a controller knows it by.
    ///
    /// [`Node::receiver_id`]'s sender-side twin, for a host that has to
    /// say what kind of thing each listed sender is (N-20): the key says
    /// who registered it — `pattern:` rows, or an attached app's
    /// namespace — and the id is what the controller's list shows.
    pub fn sender_keys(&self) -> Vec<(String, Uuid)> {
        self.lock()
            .senders
            .iter()
            .map(|entry| (entry.key.clone(), entry.sender.core.id))
            .collect()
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
    ///
    /// For a **standing** sender ([`SenderRegistration::controllable`])
    /// this is the wrong call for "it stopped sending" — that is
    /// [`Node::sender_transmitting`], the sender-side twin of
    /// [`Node::receiver_closed`]. Removing one takes a destination a
    /// controller may have routed off the network entirely, which is a
    /// reshape of what this machine offers rather than a stream ending.
    pub fn remove_sender(&self, key: &str) -> bool {
        self.lock().remove_sender(key)
    }

    /// The sender half of [`Node::receiver_left`]: off the node because its
    /// application has gone, with whatever a controller had it doing kept
    /// for when it comes back. Only [`Node::remove_sender`] forgets.
    pub fn sender_left(&self, key: &str) -> bool {
        self.lock().sender_left(key)
    }

    /// Records that a controllable sender started or stopped without a
    /// controller having asked.
    ///
    /// Two things need this and neither goes through IS-05: the operator
    /// pressing Start on this machine's own panel, and the process
    /// generating the pictures dying. Both are facts about the wire, and a
    /// node that did not follow them would tell a controller a sender is
    /// sending when nothing is on the wire — the exact silent lie M4-06
    /// spent a session chasing from the other end.
    ///
    /// `false` if there is no such controllable sender, or if it already
    /// said this — so a host may call it whenever it notices.
    pub fn sender_transmitting(&self, key: &str, on: bool) -> bool {
        self.lock().set_sender_transmitting(key, on)
    }

    /// The operator stopped this sender on its host — a deliberate Stop,
    /// not a generator dying or a host shutting down (N-22).
    ///
    /// [`Node::sender_transmitting`]`(key, false)` says the same thing about
    /// the wire, and is what a host reports on its own; this node keeps a
    /// controller's last activation through such reports, because a host
    /// shutting down makes exactly them (N-07). A deliberate Stop is the
    /// one report that must not be outlived: it also forgets that
    /// activation, and any replay of it this launch has queued, so a
    /// restart leaves the sender off. A controller that wants it on says so
    /// again.
    ///
    /// `false` if there is no such controllable sender, or nothing to do.
    pub fn sender_stopped(&self, key: &str) -> bool {
        self.lock().sender_stopped(key)
    }

    /// What every sender a controller can start is doing, for a host that
    /// wants to show it.
    pub fn sender_states(&self) -> Vec<SenderChange> {
        let registry = self.lock();
        (0..registry.senders.len())
            .filter(|index| registry.senders[*index].controllable)
            .map(|index| {
                let active = registry.senders[index].active.clone();
                is05::sender_change_for(&registry, index, &active)
            })
            .collect()
    }

    /// Carries out any scheduled sender activation whose moment has come —
    /// the sender half of [`Node::due_activations`], called on the same
    /// timer.
    pub fn due_sender_activations(&self) -> Vec<SenderChange> {
        let mut registry = self.lock();
        let mut changes = std::mem::take(&mut registry.restored_senders);
        let now = version::ResourceVersion::now();
        let due: Vec<usize> = registry
            .senders
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.controllable && entry.staged.activation.is_due(now))
            .map(|(index, _)| index)
            .collect();
        changes.extend(due.into_iter().map(|index| {
            let active = registry.activate_sender(index, now);
            is05::sender_change_for(&registry, index, &active)
        }));
        changes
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

    /// Gives a node its host's facts again — the address it is reached at,
    /// its label, its interfaces and its services — keeping every id, every
    /// resource and its port.
    ///
    /// For a node **before it is first served** (LX-18): a machine whose
    /// media card had no address when its host started built its node on
    /// `localhost`, and gives it the real address when the card gets one.
    /// Nobody off the machine has seen the node yet, so it is not a node
    /// moving (`interfaces/configuration.md`). The `href`, the device's
    /// Connection API and every sender's `manifest_href` follow; whatever
    /// changed is restamped and counted, and nothing else is.
    pub fn reconfigure(&self, config: NodeConfig) {
        self.lock().reconfigure(config);
    }

    /// Anything that went wrong reading or writing the identity file — or
    /// the file beside it that remembers what was on air (N-07). Each one
    /// means this node's resources may come back different after a restart
    /// (other ids, or unrouted), so a host should put them somewhere a
    /// person will see them rather than swallowing them.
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=Camera 4\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.10.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n";

    /// N-20: every sender comes back under the key it was registered with
    /// and the id the node lists it by, so a host can say what each is.
    #[test]
    fn every_sender_is_listed_by_its_key_and_its_listed_id() {
        const SENDER_SDP: &str = "v=0\r\n\
            o=- 1 1 IN IP4 10.0.0.5\r\n\
            s=Bars\r\n\
            t=0 0\r\n\
            m=video 5004 RTP/AVP 96\r\n\
            c=IN IP4 239.21.10.1/64\r\n\
            a=rtpmap:96 raw/90000\r\n\
            a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
            exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
            a=mediaclk:direct=0\r\n";
        let node = Node::new(NodeConfig::default(), Identity::in_memory());
        let mut ids = Vec::new();
        for key in ["pattern:Bars", "lunalux-multiview:wall20"] {
            ids.push(
                node.register_sender(&SenderRegistration {
                    key: key.into(),
                    label: key.into(),
                    description: String::new(),
                    sdp: SENDER_SDP.to_string(),
                    interface_bindings: Vec::new(),
                    controllable: key.starts_with("pattern:"),
                })
                .unwrap(),
            );
        }
        let listed: Value =
            serde_json::from_str(&node.read("/x-nmos/node/v1.3/senders").body).unwrap();
        let keys = node.sender_keys();
        assert_eq!(keys.len(), 2);
        for (key, id) in [
            ("pattern:Bars", ids[0]),
            ("lunalux-multiview:wall20", ids[1]),
        ] {
            assert!(keys.contains(&(key.to_string(), id)), "{keys:?}");
            assert!(
                listed
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["id"] == id.to_string()),
                "{id} is not the id the node lists"
            );
        }
    }

    /// N-09: the host reading its own node leaves a due activation for the
    /// host's timer, which is the caller that acts on it.
    #[test]
    fn a_hosts_own_read_leaves_a_due_activation_for_the_host() {
        let node = Node::new(NodeConfig::default(), Identity::in_memory());
        node.register_receiver(&ReceiverRegistration {
            key: "viewer-1".into(),
            label: "Viewer 1".into(),
            description: String::new(),
            interface_bindings: Vec::new(),
            media_types: Vec::new(),
            max_udp: None,
        })
        .unwrap();
        let receivers: Value =
            serde_json::from_str(&node.read("/x-nmos/node/v1.3/receivers").body).unwrap();
        let id = receivers[0]["id"].as_str().unwrap().to_string();
        let single = format!("/x-nmos/connection/v1.1/single/receivers/{id}");

        let answer = node.respond(
            "PATCH",
            &format!("{single}/staged"),
            Some(
                &json!({
                    "master_enable": true,
                    "transport_file": { "type": "application/sdp", "data": SDP },
                    "activation": {
                        "mode": "activate_scheduled_relative",
                        "requested_time": "0:0",
                    },
                })
                .to_string(),
            ),
        );
        assert_eq!(answer.response.status, 202, "{}", answer.response.body);

        // Due now, and read both ways a host reads itself.
        assert_eq!(node.read("/x-nmos/node/v1.3/self").status, 200);
        let active = node.read(&format!("{single}/active"));
        assert_eq!(active.status, 200);
        let active: Value = serde_json::from_str(&active.body).unwrap();
        assert_eq!(active["master_enable"], false, "not carried out by a read");

        let changes = node.due_activations();
        assert_eq!(changes.len(), 1, "still there for the host's timer");
        assert!(changes[0].receiving);
    }
}
