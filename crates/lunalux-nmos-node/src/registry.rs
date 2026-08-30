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

use crate::error::NodeError;
use crate::identity::Identity;
use crate::resource::{
    Core, DeviceResource, FlowResource, NodeConfig, NodeResource, SenderRegistration,
    SenderResource, SourceResource, VideoFlowFormat,
};
use crate::uuid::Uuid;
use crate::version::{Counters, VersionClock};

/// One registered sender and everything IS-04 needs to describe it.
#[derive(Debug, Clone)]
pub(crate) struct RegisteredSender {
    pub(crate) key: String,
    pub(crate) sender: SenderResource,
    pub(crate) flow: FlowResource,
    pub(crate) source: SourceResource,
    /// The transport file, served at the sender's `manifest_href`.
    pub(crate) sdp: String,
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
    counters: Counters,
}

impl NodeRegistry {
    /// Builds the node and its device, giving each the id it had last time.
    pub(crate) fn new(config: NodeConfig, mut identity: Identity) -> Self {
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
        };
        Self {
            identity,
            clock,
            config,
            node,
            device,
            senders: Vec::new(),
            counters: Counters::default(),
        }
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
        self.identity.warnings().to_vec()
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
        if key.is_empty() || key.contains(['=', '\n', '\r', '#']) {
            return Err(NodeError::BadKey {
                detail: format!(
                    "{:?} cannot be a sender key: keys must be non-empty and free of `=`, `#` and \
                     line breaks, because they name a line in this node's identity file.",
                    registration.key
                ),
            });
        }

        let parsed =
            lunalux_sdp::parse(&registration.sdp).map_err(|e| NodeError::BadTransportFile {
                name: registration.label.clone(),
                detail: e.to_string(),
            })?;
        let format = VideoFlowFormat::from_description(&registration.label, &parsed.description)?;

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
                || current.source.grain_rate != format.grain_rate;
            flow_changed = current.flow.core.label != registration.label
                || current.flow.core.description != registration.description
                || current.flow.format != format;
            sender_changed = current.sender.core.label != registration.label
                || current.sender.core.description != registration.description
                || current.sender.interface_bindings != registration.interface_bindings
                || current.sender.manifest_href != manifest_href
                || !current.sender.active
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
            grain_rate: format.grain_rate,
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
            active: true,
        };
        let entry = RegisteredSender {
            key: key.to_string(),
            sender,
            flow,
            source,
            sdp: registration.sdp.clone(),
        };

        match existing {
            Some(index) => self.senders[index] = entry,
            None => self.senders.push(entry),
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
        let key = key.trim();
        let Some(index) = self.senders.iter().position(|s| s.key == key) else {
            return false;
        };
        self.senders.remove(index);
        self.counters.sender = self.counters.sender.wrapping_add(1);
        self.counters.flow = self.counters.flow.wrapping_add(1);
        self.counters.source = self.counters.source.wrapping_add(1);
        self.restamp_device();
        true
    }

    /// The device's sender list has changed: rewrite it and say so.
    fn restamp_device(&mut self) {
        self.device.senders = self.senders.iter().map(|s| s.sender.core.id).collect();
        self.device.core.version = self.clock.stamp();
        self.counters.device = self.counters.device.wrapping_add(1);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::NodeInterface;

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
        }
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

        assert_eq!(registry.senders[0].flow.format.frame_width, 1280);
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
