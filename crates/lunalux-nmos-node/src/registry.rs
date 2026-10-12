//! What this node is currently advertising, and how it changes.
//!
//! One node, one device, and whatever senders the host has registered. The
//! Node API ([`crate::api`]) is a pure read of this; nothing here knows
//! that HTTP exists.
//!
//! # Registering is idempotent, and silence is a feature
//!
//! A host registers by **key**. Registering a key that is already there is
//! an update, not a duplicate, and an update that changes nothing restamps
//! nothing: no new `version`, no bumped `ver_*` counter, so a controller
//! watching this node sees no event. That matters because the obvious way
//! for a host to keep the node current is to re-register everything on a
//! timer, and a node that treated every such call as a change would
//! generate a stream of false alarms for everything on the network watching
//! it.

use crate::connection::{self, ActivationMode, ConnectionState, SenderConnectionState, SenderWire};
use crate::error::NodeError;
use crate::identity::Identity;
use crate::is05::{self, ReceiverChange, SenderChange};
use crate::memory::{self, Memory};
use crate::resource::{
    Core, DeviceResource, FlowFormat, FlowResource, NodeConfig, NodeResource, ReceiverRegistration,
    ReceiverResource, SenderRegistration, SenderResource, SourceResource, CONNECTION_API_VERSION,
};
use crate::uuid::Uuid;
use crate::version::{Counters, ResourceVersion, VersionClock};

/// One registered sender and everything IS-04 needs to describe it.
///
/// A **controllable** sender carries the two IS-05 documents a receiver
/// does as well: what a controller has asked of it, and what it is doing.
/// One that is not controllable never has them read, because it is not
/// listed under the connection API at all — see
/// [`SenderRegistration::controllable`].
#[derive(Debug, Clone)]
pub(crate) struct RegisteredSender {
    pub(crate) key: String,
    pub(crate) sender: SenderResource,
    pub(crate) flow: FlowResource,
    pub(crate) source: SourceResource,
    /// The transport file, served at the sender's `manifest_href`.
    pub(crate) sdp: String,
    pub(crate) controllable: bool,
    pub(crate) staged: SenderConnectionState,
    pub(crate) active: SenderConnectionState,
}

impl RegisteredSender {
    /// What this sender's own transport file says it puts on the wire —
    /// the answer to every `"auto"` a controller stages.
    pub(crate) fn wire(&self) -> SenderWire {
        connection::sender_wire(&self.sdp)
    }
}

/// One registered receiver: the IS-04 resource, and the two IS-05
/// documents that say what it is being asked to do and what it is doing.
#[derive(Debug, Clone)]
pub(crate) struct RegisteredReceiver {
    pub(crate) key: String,
    pub(crate) receiver: ReceiverResource,
    pub(crate) staged: ConnectionState,
    pub(crate) active: ConnectionState,
}

/// Why a resource is coming off the node, which decides whether what a
/// controller had it doing is kept (ADR 0022 addendum §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Departure {
    /// The operator (or the app on the operator's behalf) said this
    /// destination is gone: a slot deleted, a source deleted or set by
    /// hand. Its route is forgotten.
    Removed,
    /// The application that registered it went away — a quit, a crash, a
    /// lease that ran out. Its route is kept for when it comes back.
    Left,
}

/// The node's resources as they stand.
#[derive(Debug)]
pub(crate) struct NodeRegistry {
    identity: Identity,
    clock: VersionClock,
    config: NodeConfig,
    pub(crate) node: NodeResource,
    pub(crate) device: DeviceResource,
    pub(crate) senders: Vec<RegisteredSender>,
    pub(crate) receivers: Vec<RegisteredReceiver>,
    counters: Counters,
    /// What a controller last had on air, kept across a restart of the
    /// host (N-07, ADR 0022 addendum §2). See [`crate::memory`].
    memory: Memory,
    /// Activations made on a controller's behalf when a remembered key
    /// came back, waiting for the host to carry them out — handed over by
    /// [`crate::Node::due_activations`] like a scheduled one coming due.
    pub(crate) restored: Vec<ReceiverChange>,
    /// The sender half of `restored`.
    pub(crate) restored_senders: Vec<SenderChange>,
}

impl NodeRegistry {
    /// Builds the node and its device, giving each the id it had last time.
    pub(crate) fn new(config: NodeConfig, mut identity: Identity) -> Self {
        // Beside the identity file and named after it; a node whose
        // identity is not written down remembers nothing either.
        let memory = Memory::open(
            identity.path().map(memory::path_beside),
            memory::wall_clock(),
        );
        let mut clock = VersionClock::new();
        let [node_id, device_id] = identity.ids_for(["node", "device"]);
        let node = NodeResource {
            core: Core {
                id: node_id,
                version: clock.stamp(),
                label: config.label.clone(),
                description: config.description.clone(),
            },
            config: config.clone(),
        };
        let device = DeviceResource {
            core: Core {
                id: device_id,
                version: clock.stamp(),
                label: config.device_label.clone(),
                description: config.device_description.clone(),
            },
            node_id,
            senders: Vec::new(),
            receivers: Vec::new(),
            connection_href: format!(
                "{}/x-nmos/connection/{CONNECTION_API_VERSION}",
                config.base_url()
            ),
        };
        Self {
            identity,
            clock,
            config,
            node,
            device,
            senders: Vec::new(),
            receivers: Vec::new(),
            counters: Counters::default(),
            memory,
            restored: Vec::new(),
            restored_senders: Vec::new(),
        }
    }

    /// The address this node reaches the network by, for resolving an
    /// `"auto"` `interface_ip` into something an active document may say.
    ///
    /// The node advertises one interface, so there is exactly one answer.
    /// A host that gave a name rather than an address — `localhost`, the
    /// unconfigured default — resolves to the loopback address it means,
    /// because that is where such a node genuinely is.
    pub(crate) fn interface_address(&self) -> String {
        let host = self.config.host.trim();
        if host.parse::<std::net::IpAddr>().is_ok() {
            return host.to_string();
        }
        if host.eq_ignore_ascii_case("localhost") {
            return "127.0.0.1".to_string();
        }
        // A hostname this crate cannot resolve without doing DNS, which a
        // library crate has no business doing. 0.0.0.0 is IS-05's own way
        // of saying "whichever interface the receiver picks".
        "0.0.0.0".to_string()
    }

    /// The `ver_*` counters as they stand, for an advertiser (M6-03).
    pub(crate) fn counters(&self) -> Counters {
        self.counters
    }

    /// The names of the interfaces this node advertises.
    pub(crate) fn interface_names(&self) -> Vec<String> {
        self.config
            .interfaces
            .iter()
            .map(|interface| interface.name.clone())
            .collect()
    }

    /// Anything that went wrong loading or saving this node's identity —
    /// every one of which means "these ids may not be the same next time".
    pub(crate) fn identity_warnings(&self) -> Vec<String> {
        let mut warnings = self.identity.warnings().to_vec();
        warnings.extend(self.memory.warnings().iter().cloned());
        warnings
    }

    /// Marks what is on the node as still here, and lets go of remembered
    /// routes whose resources have not come back in a week. Cheap to call
    /// on every tick: it does its work once an hour.
    pub(crate) fn tend_memory(&mut self) {
        let receivers: Vec<String> = self.receivers.iter().map(|r| r.key.clone()).collect();
        let senders: Vec<String> = self.senders.iter().map(|s| s.key.clone()).collect();
        self.memory.tend(
            memory::wall_clock(),
            |key| receivers.iter().any(|k| k == key),
            |key| senders.iter().any(|k| k == key),
        );
    }

    /// Puts a receiver that has just come back where a controller last
    /// had it (N-07). Replays the controller's activation through the
    /// same staged-then-active path a PATCH takes, so a restored receiver
    /// is in every way one a controller has just routed, and queues the
    /// change for the host to carry out.
    fn restore_receiver(&mut self, index: usize) {
        let key = self.receivers[index].key.clone();
        let Some(patch) = self.memory.receiver(&key).cloned() else {
            return;
        };
        match connection::apply_patch(
            &self.receivers[index].staged,
            &patch,
            self.receivers[index].receiver.essence(),
        ) {
            Ok(staged) if staged.requested == Some(ActivationMode::Immediate) => {
                self.stage(index, staged.state);
                let active = self.activate(index, ResourceVersion::now());
                let change = is05::change_for(self, index, &active);
                self.restored.push(change);
            }
            // Written by this node, so unreadable means the node changed
            // what it accepts. Forgotten rather than retried every launch.
            _ => self.memory.receiver_removed(&key),
        }
    }

    /// The sender half of [`NodeRegistry::restore_receiver`].
    fn restore_sender(&mut self, index: usize) {
        let key = self.senders[index].key.clone();
        let Some(patch) = self.memory.sender(&key).cloned() else {
            return;
        };
        let wire = self.senders[index].wire();
        match connection::apply_sender_patch(&self.senders[index].staged, &patch, &wire) {
            Ok(staged) if staged.requested == Some(ActivationMode::Immediate) => {
                self.stage_sender(index, staged.state);
                let active = self.activate_sender(index, ResourceVersion::now());
                let change = is05::sender_change_for(self, index, &active);
                self.restored_senders.push(change);
            }
            _ => self.memory.sender_removed(&key),
        }
    }

    /// Adds a sender, or updates the one already registered under this key.
    ///
    /// Returns the sender's id, which is the same id across every restart
    /// for a given key.
    pub(crate) fn register_sender(
        &mut self,
        registration: &SenderRegistration,
    ) -> Result<Uuid, NodeError> {
        let key = registration.key.trim();
        check_key(&registration.key, key)?;

        let parsed =
            lunalux_sdp::parse(&registration.sdp).map_err(|e| NodeError::BadTransportFile {
                name: registration.label.clone(),
                detail: e.to_string(),
            })?;
        let format = FlowFormat::from_description(&registration.label, &parsed.description)?;

        // One write of the identity file for the three resources a sender
        // brings with it, not three.
        let [sender_id, source_id, flow_id] = self.identity.ids_for([
            &format!("sender:{key}"),
            &format!("source:{key}"),
            &format!("flow:{key}"),
        ]);
        let device_id = self.device.core.id;
        let manifest_href = format!("{}/x-manifest/{sender_id}.sdp", self.config.base_url());

        let existing = self.senders.iter().position(|s| s.key == key);

        // Restamp only what actually changed, so a host that re-registers
        // on a timer generates no events. Each resource is compared against
        // the one already published, field by field, and keeps its old
        // version when they agree.
        let mut source_changed = true;
        let mut flow_changed = true;
        let mut sender_changed = true;
        if let Some(index) = existing {
            let current = &self.senders[index];
            source_changed = current.source.core.label != registration.label
                || current.source.core.description != registration.description
                || current.source.format.source_facts() != format.source_facts();
            flow_changed = current.flow.core.label != registration.label
                || current.flow.core.description != registration.description
                || current.flow.format != format;
            sender_changed = current.sender.core.label != registration.label
                || current.sender.core.description != registration.description
                || current.sender.interface_bindings != registration.interface_bindings
                || current.sender.manifest_href != manifest_href
                || current.controllable != registration.controllable
                // A sender that exists only while it sends is active by
                // construction, so finding it inactive means it is being
                // brought back. A standing one is inactive most of the
                // time and that is not a change.
                || (!registration.controllable && !current.sender.active)
                || current.sdp != registration.sdp;
        }

        let core = |id: Uuid, version| Core {
            id,
            version,
            label: registration.label.clone(),
            description: registration.description.clone(),
        };
        let source = SourceResource {
            core: core(
                source_id,
                match (existing, source_changed) {
                    (Some(index), false) => self.senders[index].source.core.version,
                    _ => self.clock.stamp(),
                },
            ),
            device_id,
            format: format.clone(),
        };
        let flow = FlowResource {
            core: core(
                flow_id,
                match (existing, flow_changed) {
                    (Some(index), false) => self.senders[index].flow.core.version,
                    _ => self.clock.stamp(),
                },
            ),
            source_id,
            device_id,
            format,
        };
        // A controllable sender's connection state survives
        // re-registration: the host updates the transport file when the
        // stream it is generating actually starts, and that must not undo
        // the activation that asked for it.
        let wire = connection::sender_wire(&registration.sdp);
        let (staged, active) = match existing {
            // Where it sends follows the transport file it now has; what a
            // controller asked of it does not change because a stream
            // started.
            Some(index) => (
                self.senders[index].staged.clone(),
                connection::retarget_sender(&self.senders[index].active, &wire),
            ),
            None => (
                SenderConnectionState::default(),
                connection::sender_idle(&wire),
            ),
        };
        let sender = SenderResource {
            core: core(
                sender_id,
                match (existing, sender_changed) {
                    (Some(index), false) => self.senders[index].sender.core.version,
                    _ => self.clock.stamp(),
                },
            ),
            flow_id,
            device_id,
            manifest_href,
            interface_bindings: registration.interface_bindings.clone(),
            // A sender that is not controllable is registered because it is
            // already on the wire, so it is active by construction. A
            // standing one is active only while it is actually sending, and
            // that is what its own IS-05 document says.
            active: if registration.controllable {
                active.master_enable
            } else {
                true
            },
            subscription_receiver_id: active.receiver_id,
        };
        let entry = RegisteredSender {
            key: key.to_string(),
            sender,
            flow,
            source,
            sdp: registration.sdp.clone(),
            controllable: registration.controllable,
            staged,
            active,
        };

        match existing {
            Some(index) => self.senders[index] = entry,
            None => self.senders.push(entry),
        }
        // Back after a restart of the host, and a controller had it on:
        // on again (N-07). Only a sender a controller can start was ever
        // started by one.
        if existing.is_none() && registration.controllable {
            let index = self.senders.len() - 1;
            self.memory.seen(key, memory::wall_clock());
            self.restore_sender(index);
        }
        if source_changed {
            self.counters.source = self.counters.source.wrapping_add(1);
        }
        if flow_changed {
            self.counters.flow = self.counters.flow.wrapping_add(1);
        }
        if sender_changed {
            self.counters.sender = self.counters.sender.wrapping_add(1);
        }
        // The device lists its senders, so a *new* one changes the device
        // too. An update to an existing sender does not.
        if existing.is_none() {
            self.restamp_device();
        }
        Ok(sender_id)
    }

    /// Takes a sender (and its flow and source) out of what this node
    /// advertises. `false` if nothing was registered under that key.
    ///
    /// The resources go away rather than going inactive. For the senders
    /// this hosts today — a pattern generator that exists only while it is
    /// running — "there is no such sender" is the true statement, and a
    /// sender left behind advertising `active: false` would be one a
    /// controller could still try to route from. Their identities survive
    /// in the state file, so the same sender started again is the same
    /// sender.
    pub(crate) fn remove_sender(&mut self, key: &str) -> bool {
        self.take_sender(key, Departure::Removed)
    }

    /// Takes a sender off this node because the application that
    /// registered it has gone — keeping what a controller had it doing
    /// (N-08, ADR 0022 addendum §3).
    pub(crate) fn sender_left(&mut self, key: &str) -> bool {
        self.take_sender(key, Departure::Left)
    }

    fn take_sender(&mut self, key: &str, departure: Departure) -> bool {
        let key = key.trim();
        let Some(index) = self.senders.iter().position(|s| s.key == key) else {
            return false;
        };
        self.senders.remove(index);
        match departure {
            // Taken off on purpose: whatever a controller had it doing does
            // not come back with it (N-07).
            Departure::Removed => self.memory.sender_removed(key),
            // Its app has gone and will be back: what a controller had it
            // doing comes back with it.
            Departure::Left => self.memory.left(key, memory::wall_clock()),
        }
        self.counters.sender = self.counters.sender.wrapping_add(1);
        self.counters.flow = self.counters.flow.wrapping_add(1);
        self.counters.source = self.counters.source.wrapping_add(1);
        self.restamp_device();
        true
    }

    /// Takes the host's facts again — address, label, interfaces, services
    /// — keeping every id, every resource and the port (LX-18). Everything
    /// that carries one of those facts is restamped, and only that.
    pub(crate) fn reconfigure(&mut self, mut config: NodeConfig) {
        config.port = self.config.port;
        if config == self.config {
            return;
        }
        self.config = config.clone();
        self.node.core.label = config.label.clone();
        self.node.core.description = config.description.clone();
        self.node.config = config.clone();
        self.node.core.version = self.clock.stamp();
        self.counters.node = self.counters.node.wrapping_add(1);

        self.device.core.label = config.device_label.clone();
        self.device.core.description = config.device_description.clone();
        self.device.connection_href = format!(
            "{}/x-nmos/connection/{CONNECTION_API_VERSION}",
            config.base_url()
        );
        self.restamp_device();

        let base = config.base_url();
        let mut moved = false;
        for entry in &mut self.senders {
            let href = format!("{base}/x-manifest/{}.sdp", entry.sender.core.id);
            if entry.sender.manifest_href != href {
                entry.sender.manifest_href = href;
                entry.sender.core.version = self.clock.stamp();
                moved = true;
            }
        }
        if moved {
            self.counters.sender = self.counters.sender.wrapping_add(1);
        }
    }

    /// The device's sender list has changed: rewrite it and say so.
    fn restamp_device(&mut self) {
        self.device.senders = self.senders.iter().map(|s| s.sender.core.id).collect();
        self.device.receivers = self.receivers.iter().map(|r| r.receiver.core.id).collect();
        self.device.core.version = self.clock.stamp();
        self.counters.device = self.counters.device.wrapping_add(1);
    }

    /// Declares a receiver, or updates the one already under this key.
    ///
    /// Unlike a sender, a receiver is **not** removed when nothing is using
    /// it: it is a standing destination (ADR 0018), and a controller that
    /// could only route to this machine while a window was already open
    /// would have nothing to open one with. Its connection state is left
    /// alone on re-registration, so a host may declare its receivers on
    /// every launch without cutting whatever they are carrying.
    pub(crate) fn register_receiver(
        &mut self,
        registration: &ReceiverRegistration,
    ) -> Result<Uuid, NodeError> {
        let key = registration.key.trim();
        check_key(&registration.key, key)?;
        let interface = self.interface_address();
        let [receiver_id] = self.identity.ids_for([&format!("receiver:{key}")]);
        let existing = self.receivers.iter().position(|r| r.key == key);

        let changed = match existing {
            None => true,
            Some(index) => {
                let current = &self.receivers[index].receiver;
                current.core.label != registration.label
                    || current.core.description != registration.description
                    || current.interface_bindings != registration.interface_bindings
                    || current.media_types != registration.advertised_media_types()
                    || current.max_udp != registration.max_udp
            }
        };
        let version = match (existing, changed) {
            (Some(index), false) => self.receivers[index].receiver.core.version,
            _ => self.clock.stamp(),
        };
        let (staged, active, subscription, is_active) = match existing {
            Some(index) => {
                let current = &self.receivers[index];
                (
                    current.staged.clone(),
                    current.active.clone(),
                    current.receiver.subscription_sender_id,
                    current.receiver.active,
                )
            }
            None => (
                ConnectionState::default(),
                connection::idle(&interface),
                None,
                false,
            ),
        };
        let entry = RegisteredReceiver {
            key: key.to_string(),
            receiver: ReceiverResource {
                core: Core {
                    id: receiver_id,
                    version,
                    label: registration.label.clone(),
                    description: registration.description.clone(),
                },
                device_id: self.device.core.id,
                interface_bindings: registration.interface_bindings.clone(),
                subscription_sender_id: subscription,
                active: is_active,
                media_types: registration.advertised_media_types(),
                max_udp: registration.max_udp,
            },
            staged,
            active,
        };
        match existing {
            Some(index) => self.receivers[index] = entry,
            None => self.receivers.push(entry),
        }
        if changed {
            self.counters.receiver = self.counters.receiver.wrapping_add(1);
        }
        // Back after a restart of the host, and a controller had it
        // routed: routed again (N-07).
        if existing.is_none() {
            let index = self.receivers.len() - 1;
            self.memory.seen(key, memory::wall_clock());
            self.restore_receiver(index);
        }
        if existing.is_none() {
            self.restamp_device();
        }
        Ok(receiver_id)
    }

    /// Takes a receiver out of what this node advertises. `false` if
    /// nothing was registered under that key.
    ///
    /// The deliberate counterpart to the rule above: a receiver is not
    /// removed because nothing is *using* it, but it is removed when the
    /// operator says this machine no longer has that destination. Those
    /// are different events, and only the second one is a reshape of the
    /// machine's identity — which is what `ver_rcv` exists to announce.
    ///
    /// The identity is kept in the state file, so a slot deleted and
    /// named again next week comes back as the same resource with the
    /// same UUID, and a controller's saved route to it still points
    /// somewhere real.
    pub(crate) fn remove_receiver(&mut self, key: &str) -> bool {
        self.take_receiver(key, Departure::Removed)
    }

    /// Takes a receiver off this node because the application that
    /// registered it has gone — keeping what a controller had it receiving
    /// (N-08, ADR 0022 addendum §3).
    pub(crate) fn receiver_left(&mut self, key: &str) -> bool {
        self.take_receiver(key, Departure::Left)
    }

    fn take_receiver(&mut self, key: &str, departure: Departure) -> bool {
        let key = key.trim();
        let Some(index) = self.receivers.iter().position(|r| r.key == key) else {
            return false;
        };
        self.receivers.remove(index);
        match departure {
            Departure::Removed => self.memory.receiver_removed(key),
            Departure::Left => self.memory.left(key, memory::wall_clock()),
        }
        self.counters.receiver = self.counters.receiver.wrapping_add(1);
        self.restamp_device();
        true
    }

    /// The receiver with this IS-04 id, if there is one.
    pub(crate) fn receiver_index(&self, id: &str) -> Option<usize> {
        self.receivers
            .iter()
            .position(|r| r.receiver.core.id.to_string() == id)
    }

    /// Replaces a receiver's staged document.
    pub(crate) fn stage(&mut self, index: usize, staged: ConnectionState) {
        self.receivers[index].staged = staged;
    }

    /// Commits a receiver's staged document onto its active one.
    ///
    /// Returns what the activation looks like from outside — the document a
    /// controller reads back, and enough for a host to open or close a
    /// window with. The IS-04 receiver's `subscription` follows, because a
    /// controller reading only the Node API has no other way to see that
    /// something is being received here.
    pub(crate) fn activate(&mut self, index: usize, at: ResourceVersion) -> ConnectionState {
        let interface = self.interface_address();
        let staged = self.receivers[index].staged.clone();
        let active = connection::activate(&staged, &interface, at);
        let entry = &mut self.receivers[index];
        entry.active = active.clone();
        entry.staged = connection::clear_activation(&staged);
        entry.receiver.subscription_sender_id = active.sender_id;
        entry.receiver.active = active.master_enable;
        entry.receiver.core.version = self.clock.stamp();
        self.counters.receiver = self.counters.receiver.wrapping_add(1);
        // A controller's activation, and the only thing remembered across
        // a restart of the host (see `crate::memory` for why a host's own
        // reports are not).
        let key = entry.key.clone();
        self.memory
            .receiver_activated(&key, &active, memory::wall_clock());
        active
    }

    /// Marks a receiver as no longer receiving without a controller having
    /// asked — what a viewer window being closed by hand means (ADR 0018:
    /// the receiver is the destination, the window is not).
    ///
    /// The transport parameters are left exactly as they were: they are
    /// still a true record of where this receiver was pointed, and IS-05
    /// only requires `master_enable` to say whether it is being used.
    pub(crate) fn deactivate(&mut self, key: &str) -> bool {
        let Some(index) = self.receivers.iter().position(|r| r.key == key) else {
            return false;
        };
        if !self.receivers[index].active.master_enable {
            return false;
        }
        let entry = &mut self.receivers[index];
        entry.active.master_enable = false;
        entry.staged.master_enable = false;
        entry.receiver.active = false;
        entry.receiver.core.version = self.clock.stamp();
        self.counters.receiver = self.counters.receiver.wrapping_add(1);
        true
    }

    /// The **controllable** sender with this IS-04 id, if there is one.
    ///
    /// Deliberately not "any sender with this id": a sender that answers no
    /// connection management must be absent from the connection API rather
    /// than present and refusing, or a controller cannot tell "not mine to
    /// start" from "not there".
    pub(crate) fn sender_index(&self, id: &str) -> Option<usize> {
        self.senders
            .iter()
            .position(|s| s.controllable && s.sender.core.id.to_string() == id)
    }

    /// Every sender a controller may start and stop, in list order.
    pub(crate) fn controllable_senders(&self) -> impl Iterator<Item = &RegisteredSender> {
        self.senders.iter().filter(|sender| sender.controllable)
    }

    /// Replaces a sender's staged document.
    pub(crate) fn stage_sender(&mut self, index: usize, staged: SenderConnectionState) {
        self.senders[index].staged = staged;
    }

    /// Commits a sender's staged document onto its active one.
    ///
    /// The IS-04 sender follows, because `subscription.active` is where a
    /// controller reading only the Node API sees whether this sender is on
    /// — the mirror of what [`NodeRegistry::activate`] does for a receiver.
    pub(crate) fn activate_sender(
        &mut self,
        index: usize,
        at: ResourceVersion,
    ) -> SenderConnectionState {
        let wire = self.senders[index].wire();
        let staged = self.senders[index].staged.clone();
        let active = connection::activate_sender(&staged, &wire, at);
        let entry = &mut self.senders[index];
        entry.active = active.clone();
        entry.staged = connection::clear_sender_activation(&staged);
        entry.sender.active = active.master_enable;
        entry.sender.subscription_receiver_id = active.receiver_id;
        entry.sender.core.version = self.clock.stamp();
        self.counters.sender = self.counters.sender.wrapping_add(1);
        let key = entry.key.clone();
        self.memory
            .sender_activated(&key, &active, memory::wall_clock());
        active
    }

    /// Records that a controllable sender started or stopped without a
    /// controller having asked — the operator pressed Start on the panel,
    /// or the process generating the pictures died.
    ///
    /// The counterpart of [`NodeRegistry::deactivate`], and the reason a
    /// standing sender can be driven from both doors without the two
    /// disagreeing. `false` if there is no such sender or it already said
    /// this, so a host may call it whenever it notices.
    pub(crate) fn set_sender_transmitting(&mut self, key: &str, on: bool) -> bool {
        let key = key.trim();
        let Some(index) = self
            .senders
            .iter()
            .position(|s| s.key == key && s.controllable)
        else {
            return false;
        };
        if self.senders[index].active.master_enable == on {
            return false;
        }
        let entry = &mut self.senders[index];
        entry.active.master_enable = on;
        entry.staged.master_enable = on;
        entry.sender.active = on;
        entry.sender.core.version = self.clock.stamp();
        self.counters.sender = self.counters.sender.wrapping_add(1);
        true
    }

    /// The operator stopped this controllable sender on its host (N-22):
    /// off the wire, and whatever a controller last had it doing forgotten,
    /// so a restart leaves it off — including a replay of that activation
    /// already queued by this launch's registration. Returns whether there
    /// was anything to forget or say.
    pub(crate) fn sender_stopped(&mut self, key: &str) -> bool {
        let key = key.trim();
        if !self.senders.iter().any(|s| s.key == key && s.controllable) {
            return false;
        }
        let queued = self.restored_senders.len();
        self.restored_senders.retain(|change| change.key != key);
        let remembered = self.memory.sender(key).is_some();
        self.memory.sender_removed(key);
        let said = self.set_sender_transmitting(key, false);
        said || remembered || queued != self.restored_senders.len()
    }

    /// The transport file for a sender id, as served at its
    /// `manifest_href`.
    pub(crate) fn transport_file(&self, sender_id: &str) -> Option<&str> {
        self.senders
            .iter()
            .find(|s| s.sender.core.id.to_string() == sender_id)
            .map(|s| s.sdp.as_str())
    }
}

/// A key has to survive a round trip through the identity file, which is
/// a text file of `key = uuid` lines.
fn check_key(given: &str, trimmed: &str) -> Result<(), NodeError> {
    if trimmed.is_empty() || trimmed.contains(['=', '\n', '\r', '#']) {
        return Err(NodeError::BadKey {
            detail: format!(
                "{given:?} cannot be a resource key: keys must be non-empty and free of `=`, `#` \
                 and line breaks, because they name a line in this node's identity file."
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::NodeInterface;
    use serde_json::json;

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.5\r\n\
        s=LunaLux demo\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.21.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn registry() -> NodeRegistry {
        NodeRegistry::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "10.0.0.5".into(),
                port: 7811,
                interfaces: vec![NodeInterface::from_mac("en7", [1, 2, 3, 4, 5, 6])],
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        )
    }

    fn registration() -> SenderRegistration {
        SenderRegistration {
            key: "demo".into(),
            label: "LunaLux demo".into(),
            description: "100% colour bars, 1920x1080@60".into(),
            sdp: SDP.to_string(),
            interface_bindings: vec!["en7".into()],
            controllable: false,
        }
    }

    /// LX-18: a node built before its card had an address takes the address
    /// when it comes, and keeps its ids and its port. Everything that names
    /// the address follows; nothing changes when nothing did.
    #[test]
    fn a_node_takes_its_address_when_its_card_gets_one() {
        let mut registry = NodeRegistry::new(
            NodeConfig {
                label: "LunaLux (localhost)".into(),
                host: "localhost".into(),
                port: 7811,
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        );
        registry.register_sender(&registration()).unwrap();
        let ids = (registry.node.core.id, registry.device.core.id);
        let sender = registry.senders[0].sender.clone();
        let before = registry.counters();

        let addressed = NodeConfig {
            label: "LunaLux (10.0.0.155)".into(),
            host: "10.0.0.155".into(),
            // Ignored: the port is the one the node was built with.
            port: 9999,
            interfaces: vec![NodeInterface::from_mac("ens6", [1, 2, 3, 4, 5, 6])],
            ..NodeConfig::default()
        };
        registry.reconfigure(addressed.clone());

        assert_eq!((registry.node.core.id, registry.device.core.id), ids);
        let node = registry.node.to_json();
        assert_eq!(node["href"], "http://10.0.0.155:7811/");
        assert_eq!(node["api"]["endpoints"][0]["host"], "10.0.0.155");
        assert_eq!(node["label"], "LunaLux (10.0.0.155)");
        assert_eq!(node["interfaces"][0]["name"], "ens6");
        assert_eq!(
            registry.device.connection_href,
            "http://10.0.0.155:7811/x-nmos/connection/v1.1"
        );
        let moved = &registry.senders[0].sender;
        assert_eq!(moved.core.id, sender.core.id);
        assert_eq!(
            moved.manifest_href,
            format!("http://10.0.0.155:7811/x-manifest/{}.sdp", sender.core.id)
        );
        assert!(moved.core.version > sender.core.version);
        let after = registry.counters();
        assert_ne!(after.node, before.node);
        assert_ne!(after.device, before.device);
        assert_ne!(after.sender, before.sender);

        // The same facts again change nothing.
        registry.reconfigure(addressed);
        assert_eq!(registry.counters(), after);
    }

    /// The panel's Start button and a generator that dies both change what
    /// is on the wire without any controller having asked. A node that did
    /// not follow them would tell a controller a sender is sending when
    /// nothing is.
    #[test]
    fn a_standing_sender_follows_the_wire_when_nobody_asked_over_is05() {
        let mut registry = registry();
        registry
            .register_sender(&SenderRegistration {
                controllable: true,
                ..registration()
            })
            .unwrap();
        assert!(!registry.senders[0].sender.active);

        assert!(registry.set_sender_transmitting("demo", true));
        assert!(registry.senders[0].sender.active);
        assert!(registry.senders[0].active.master_enable);
        assert!(
            !registry.set_sender_transmitting("demo", true),
            "saying the same thing twice is not a change"
        );

        assert!(registry.set_sender_transmitting("demo", false));
        assert!(!registry.senders[0].sender.active);
    }

    /// A sender no controller may start is not one this drives either: it
    /// exists only while it is already sending, so it is active by
    /// construction and there is nothing to switch.
    #[test]
    fn a_sender_that_exists_only_while_it_sends_is_not_switched_this_way() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        assert!(!registry.set_sender_transmitting("demo", false));
        assert!(registry.senders[0].sender.active);
    }

    #[test]
    fn a_registered_sender_brings_a_flow_and_a_source_with_it() {
        let mut registry = registry();
        let id = registry.register_sender(&registration()).unwrap();
        assert_eq!(registry.senders.len(), 1);
        let entry = &registry.senders[0];
        assert_eq!(entry.sender.core.id, id);
        assert_eq!(entry.sender.flow_id, entry.flow.core.id);
        assert_eq!(entry.flow.source_id, entry.source.core.id);
        assert_eq!(entry.sender.device_id, registry.device.core.id);
        assert_eq!(registry.device.senders, vec![id]);
        assert_eq!(
            entry.sender.manifest_href,
            format!("http://10.0.0.5:7811/x-manifest/{id}.sdp")
        );
    }

    #[test]
    fn registering_the_same_thing_again_changes_nothing_and_says_nothing() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        let after_first = registry.counters();
        let versions = (
            registry.senders[0].sender.core.version,
            registry.senders[0].flow.core.version,
            registry.senders[0].source.core.version,
            registry.device.core.version,
        );

        registry.register_sender(&registration()).unwrap();

        assert_eq!(registry.senders.len(), 1);
        assert_eq!(registry.counters(), after_first, "a no-op bumped a counter");
        assert_eq!(
            (
                registry.senders[0].sender.core.version,
                registry.senders[0].flow.core.version,
                registry.senders[0].source.core.version,
                registry.device.core.version,
            ),
            versions,
            "a no-op restamped a resource"
        );
    }

    #[test]
    fn changing_the_label_restamps_every_resource_that_carries_it() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        let before = registry.counters();
        let sender_version = registry.senders[0].sender.core.version;

        let mut renamed = registration();
        renamed.label = "Bench pattern".into();
        registry.register_sender(&renamed).unwrap();

        assert_eq!(registry.counters().sender, before.sender.wrapping_add(1));
        assert_eq!(registry.counters().flow, before.flow.wrapping_add(1));
        assert_eq!(registry.counters().source, before.source.wrapping_add(1));
        // The device's own list did not change, so the device did not.
        assert_eq!(registry.counters().device, before.device);
        assert!(registry.senders[0].sender.core.version > sender_version);
        assert_eq!(registry.senders[0].sender.core.label, "Bench pattern");
    }

    #[test]
    fn changing_only_the_stream_restamps_the_sender_and_the_flow() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        let before = registry.counters();

        let mut smaller = registration();
        smaller.sdp = SDP.replace("width=1920; height=1080;", "width=1280; height=720;");
        registry.register_sender(&smaller).unwrap();

        let FlowFormat::Video(format) = &registry.senders[0].flow.format else {
            panic!("a 2110-20 description is a video flow");
        };
        assert_eq!(format.frame_width, 1280);
        assert_eq!(registry.counters().flow, before.flow.wrapping_add(1));
        assert_eq!(registry.counters().sender, before.sender.wrapping_add(1));
        // The source generates pictures at the same rate as before, so it
        // is genuinely unchanged.
        assert_eq!(registry.counters().source, before.source);
    }

    #[test]
    fn removing_a_sender_takes_its_flow_and_source_with_it() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        let before = registry.counters();

        assert!(registry.remove_sender("demo"));

        assert!(registry.senders.is_empty());
        assert!(registry.device.senders.is_empty());
        assert_eq!(registry.counters().sender, before.sender.wrapping_add(1));
        assert_eq!(registry.counters().device, before.device.wrapping_add(1));
        assert!(
            !registry.remove_sender("demo"),
            "removing twice must be false"
        );
    }

    #[test]
    fn a_sender_keeps_its_identity_when_it_comes_back() {
        let mut registry = registry();
        let first = registry.register_sender(&registration()).unwrap();
        registry.remove_sender("demo");
        let second = registry.register_sender(&registration()).unwrap();
        assert_eq!(first, second, "the same sender must be the same resource");
    }

    /// OBS-10: a receiver advertises what its host said it can decode,
    /// `video/raw` when it said nothing, and a change to it is announced
    /// like any other change a controller must re-read.
    #[test]
    fn a_receiver_advertises_the_media_types_its_host_declared() {
        let mut registry = registry();
        registry.register_receiver(&viewer("viewer:Left")).unwrap();
        let caps =
            |registry: &NodeRegistry| registry.receivers[0].receiver.to_json()["caps"].clone();
        assert_eq!(caps(&registry)["media_types"], json!(["video/raw"]));

        let before = registry.counters().receiver;
        let decoding = ReceiverRegistration {
            media_types: vec!["video/raw".into(), "video/pyrowave".into()],
            ..viewer("viewer:Left")
        };
        registry.register_receiver(&decoding).unwrap();
        assert_eq!(
            caps(&registry)["media_types"],
            json!(["video/raw", "video/pyrowave"])
        );
        assert_ne!(
            registry.counters().receiver,
            before,
            "a new capability is a change a controller must hear about"
        );
    }

    /// ADR 0035 decision 4: a receiver's `caps.constraint_sets` names the
    /// largest datagram it takes only when it takes more than the
    /// standard — nothing declared means nothing advertised, the same
    /// omission rule `MAXUDP` itself follows — and a change to it is a
    /// change a controller must hear about, exactly like `media_types`.
    #[test]
    fn a_receiver_advertises_the_largest_datagram_it_takes() {
        let mut registry = registry();
        registry.register_receiver(&viewer("viewer:Left")).unwrap();
        let caps =
            |registry: &NodeRegistry| registry.receivers[0].receiver.to_json()["caps"].clone();
        assert_eq!(
            caps(&registry).get("constraint_sets"),
            None,
            "nothing declared is nothing advertised"
        );

        let before = registry.counters().receiver;
        let jumbo_capable = ReceiverRegistration {
            max_udp: Some(8960),
            ..viewer("viewer:Left")
        };
        registry.register_receiver(&jumbo_capable).unwrap();
        assert_eq!(
            caps(&registry)["constraint_sets"],
            json!([{ "urn:x-lunalux:cap:transport:max_udp": { "maximum": 8960 } }])
        );
        assert_ne!(
            registry.counters().receiver,
            before,
            "a new cap is a change a controller must hear about"
        );
    }

    #[test]
    fn every_resource_on_the_node_has_a_different_id() {
        let mut registry = registry();
        registry.register_sender(&registration()).unwrap();
        let entry = &registry.senders[0];
        let ids = [
            registry.node.core.id,
            registry.device.core.id,
            entry.sender.core.id,
            entry.flow.core.id,
            entry.source.core.id,
        ];
        let mut unique = ids.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "two resources share an id");
    }

    fn viewer(key: &str) -> ReceiverRegistration {
        ReceiverRegistration {
            key: key.into(),
            label: format!("Test Mac.viewer.{key}"),
            description: "A viewer window on this machine.".into(),
            interface_bindings: vec!["en7".into()],

            media_types: Vec::new(),
            max_udp: None,
        }
    }

    /// Reshaping is the one thing that takes a destination away, and it
    /// has to be announced: `ver_rcv` and the device's own list both move,
    /// because a controller watching this node has to learn that a place
    /// it could route to is gone (M6-08).
    #[test]
    fn removing_a_receiver_takes_it_off_the_device_and_says_so() {
        let mut registry = registry();
        registry.register_receiver(&viewer("viewer:Left")).unwrap();
        let right = registry.register_receiver(&viewer("viewer:Right")).unwrap();
        let before = registry.counters();

        assert!(registry.remove_receiver("viewer:Left"));

        assert_eq!(registry.receivers.len(), 1);
        assert_eq!(registry.device.receivers, vec![right]);
        assert_eq!(
            registry.counters().receiver,
            before.receiver.wrapping_add(1)
        );
        assert_eq!(registry.counters().device, before.device.wrapping_add(1));
        assert!(
            !registry.remove_receiver("viewer:Left"),
            "removing twice must be false"
        );
    }

    /// The property M6-08's acceptance pins: a slot that keeps its name
    /// keeps its UUID, so a controller's saved route survives the reshape
    /// — and a slot that comes *back* under the same name comes back as
    /// the same resource rather than as a new one.
    #[test]
    fn a_receiver_keeps_its_identity_across_a_reshape() {
        let mut registry = registry();
        let left = registry.register_receiver(&viewer("viewer:Left")).unwrap();
        let right = registry.register_receiver(&viewer("viewer:Right")).unwrap();

        // The operator goes from two slots to three, keeping both names.
        registry.remove_receiver("viewer:Right");
        assert_eq!(
            registry.register_receiver(&viewer("viewer:Left")).unwrap(),
            left,
            "a slot nobody touched changed identity"
        );
        assert_eq!(
            registry.register_receiver(&viewer("viewer:Right")).unwrap(),
            right,
            "a slot that came back is the same destination it was"
        );
        assert_ne!(
            registry
                .register_receiver(&viewer("viewer:Middle"))
                .unwrap(),
            left
        );
        assert_eq!(registry.receivers.len(), 3);
    }

    #[test]
    fn a_key_that_would_corrupt_the_identity_file_is_refused() {
        let mut registry = registry();
        for bad in ["", "   ", "a=b", "two\nlines", "#comment"] {
            let mut registration = registration();
            registration.key = bad.to_string();
            assert!(
                matches!(
                    registry.register_sender(&registration),
                    Err(NodeError::BadKey { .. })
                ),
                "{bad:?} was accepted as a key"
            );
        }
    }

    #[test]
    fn an_unreadable_transport_file_is_refused_by_name() {
        let mut registry = registry();
        let mut broken = registration();
        broken.sdp = "this is not an SDP".into();
        let error = registry.register_sender(&broken).unwrap_err();
        assert!(
            matches!(&error, NodeError::BadTransportFile { name, .. } if name == "LunaLux demo"),
            "{error}"
        );
        assert!(registry.senders.is_empty(), "a refused sender was kept");
    }

    #[test]
    fn the_transport_file_comes_back_for_the_sender_that_registered_it() {
        let mut registry = registry();
        let id = registry.register_sender(&registration()).unwrap();
        assert_eq!(registry.transport_file(&id.to_string()), Some(SDP));
        assert_eq!(registry.transport_file("nonsense"), None);
    }

    #[test]
    fn two_senders_are_two_resources_with_two_identities() {
        let mut registry = registry();
        let demo = registry.register_sender(&registration()).unwrap();
        let mut second = registration();
        second.key = "loopback".into();
        second.label = "Loopback check".into();
        let loopback = registry.register_sender(&second).unwrap();

        assert_ne!(demo, loopback);
        assert_eq!(registry.senders.len(), 2);
        assert_eq!(registry.device.senders, vec![demo, loopback]);
    }
}
