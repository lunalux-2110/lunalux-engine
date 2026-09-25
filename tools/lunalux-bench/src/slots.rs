//! Viewer slots: the destinations this machine offers, and what they are
//! called to everybody else.
//!
//! M6-04 gave this machine four receivers named `Viewer 1`–`Viewer 4`,
//! compiled in. M6-08 replaces the constant with the operator: the slots
//! are `[viewer] slots` in the settings file, and the machine advertises
//! exactly the ones named there — the owner's ask, verbatim:
//!
//! > *"i could decide i want to view 2 streams, it would only advertise 2
//! > streams, or i could decide i want 4 streams (maybe at 720p) and i
//! > could advertise MultiviewTopLeft MultiviewTopRight etc."*
//!
//! What did **not** change is why M6-04 was right to declare them up
//! front (ADR 0018): a slot exists before anything is routed to it, so a
//! controller has somewhere to send video *before* a window is open —
//! routing is what opens the window.
//!
//! # Three names for one slot, and which is which
//!
//! | | Example | Who reads it |
//! |---|---|---|
//! | **name** | `MultiviewTopLeft` | the operator, in Settings and on this machine's own page |
//! | **key** | `viewer:MultiviewTopLeft` | nobody — it is the line in the node's identity file that remembers the slot's UUID |
//! | **label** | `Rack 3 Mac.viewer.MultiviewTopLeft` | a controller on another machine, in a flat list of every destination on the network |
//!
//! The **label** is the owner's `hostname.viewer.slotname` shape, with
//! this machine's node label standing in for the hostname. A controller
//! shows receivers from every node in one list, and `MultiviewTopLeft` on
//! its own does not say *whose* top left — three machines in a rack would
//! offer three identical names. Qualifying it here costs nothing to a
//! controller that groups by node (it still has `device_id`) and rescues
//! every controller that does not.
//!
//! The node label rather than the machine's hostname is deliberate:
//! LunaLux does not read the hostname (M6-02 — "an honest generated name
//! beats a hostname read through a widened API"), and `node.label` is
//! already the one place an operator says which machine this is. An
//! unnamed machine gets `LunaLux (10.0.0.5).viewer.Left`, which is ugly
//! and unambiguous; one the operator has named gets `Rack 3
//! Mac.viewer.Left`, which is neither.
//!
//! The literal middle component is what makes the shape readable rather
//! than merely long: it says the thing on the end is somewhere to *look*
//! at video on that machine, and not one of its senders or a converter's
//! SDI input.
//!
//! # Formats are out of scope (M6-08)
//!
//! The owner's "(maybe at 720p)" is not implemented and is not implied by
//! anything here: a slot has a name and nothing else. When it lands, it
//! belongs in the IS-04 receiver's `caps` — `constraint_sets` beside the
//! `caps.media_types` the receiver already publishes
//! (`lunalux-nmos-node/src/resource.rs`) — so that a controller refuses an
//! impossible route instead of this machine accepting one and showing
//! nothing.

use lunalux_config::Config;
use lunalux_nmos_node::ReceiverRegistration;

/// What a slot's identity is filed under, and the prefix that tells this
/// machine's own receivers apart from any other kind a later feature
/// registers on the same node.
const KEY_PREFIX: &str = "viewer:";

/// The middle component of the advertised label — see the module docs.
const LABEL_MIDDLE: &str = "viewer";

/// What a controller is told routing to one of these does. Written for
/// somebody meeting this machine for the first time in a list.
const DESCRIPTION: &str = "A viewer tile on this machine. Routing a stream here opens it.";

/// One declared destination, in all three of its names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// What the operator called it: `MultiviewTopLeft`.
    pub name: String,
    /// The node resource key, which is also the line in the identity file
    /// that remembers this slot's UUID.
    pub key: String,
    /// What a controller elsewhere sees:
    /// `Rack 3 Mac.viewer.MultiviewTopLeft`.
    pub label: String,
}

impl Slot {
    /// This slot as the node wants to hear about it: where it listens, and
    /// what it can be given ([`decodable_media_types`]).
    pub fn registration(
        &self,
        interface_bindings: Vec<String>,
        media_types: Vec<String>,
    ) -> ReceiverRegistration {
        ReceiverRegistration {
            key: self.key.clone(),
            label: self.label.clone(),
            description: DESCRIPTION.to_string(),
            interface_bindings,
            media_types,
        }
    }
}

/// What a viewer slot on this machine can be given (OBS-10): uncompressed
/// video, and the media type of every codec plugin in the operator's codec
/// directory that decodes.
///
/// Asked of the codec host's own loader, because the viewer a routed slot
/// opens resolves its decoder the same way from the same directory — so a
/// slot advertises `video/pyrowave` exactly when that viewer would find a
/// PyroWave decoder, and a controller is never offered a route that opens a
/// window saying there is no codec. A directory that cannot be read
/// advertises uncompressed video alone.
pub fn decodable_media_types() -> Vec<String> {
    let mut types = vec!["video/raw".to_string()];
    if let Ok(registry) = lunalux_codec_host::CodecRegistry::load(None) {
        for plugin in registry.plugins() {
            let media_type = format!("video/{}", plugin.info().media_subtype);
            if plugin.info().can_decode() && !types.contains(&media_type) {
                types.push(media_type);
            }
        }
    }
    types
}

/// The slots this machine offers, in the order the operator listed them.
///
/// `machine` is the node's label — the name this machine goes by on the
/// network — and it is passed in rather than read from `config` because
/// the node binds its own name at startup and does not follow a later
/// settings change (`interfaces/configuration.md`). A slot renamed mid
/// session must not quietly re-qualify itself against a machine name
/// nothing else is using yet.
pub fn declared(config: &Config, machine: &str) -> Vec<Slot> {
    config
        .viewer_slots()
        .into_iter()
        .map(|name| Slot {
            key: key_for(&name),
            label: label_for(machine, &name),
            name,
        })
        .collect()
}

/// The resource key a slot of this name is remembered under.
pub fn key_for(name: &str) -> String {
    format!("{KEY_PREFIX}{name}")
}

/// The name back out of a key, for turning a [`ReceiverChange`] into
/// something to say to the operator whose page says `Left`, not
/// `viewer:Left`.
///
/// `None` for a key this module did not write — a receiver some later
/// feature registers on the same node is not a viewer slot, and must not
/// be shown as one.
///
/// [`ReceiverChange`]: lunalux_nmos_node::ReceiverChange
pub fn name_of_key(key: &str) -> Option<&str> {
    key.strip_prefix(KEY_PREFIX)
}

/// The advertised label for a slot on a machine of this name.
pub fn label_for(machine: &str, name: &str) -> String {
    format!("{machine}.{LABEL_MIDDLE}.{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_says_whose_it_is_and_which_it_is() {
        // The owner's shape, and the case it exists for: two machines with
        // the same layout offer four slots each, and a controller showing
        // all eight in one list can still tell them apart.
        assert_eq!(
            label_for("Rack 3 Mac", "MultiviewTopLeft"),
            "Rack 3 Mac.viewer.MultiviewTopLeft"
        );
        assert_ne!(
            label_for("Rack 3 Mac", "MultiviewTopLeft"),
            label_for("Rack 4 Mac", "MultiviewTopLeft")
        );
    }

    /// An unnamed machine is still distinguishable, because the generated
    /// node label already carries this machine's address (M6-02).
    #[test]
    fn a_machine_nobody_named_still_qualifies_its_slots() {
        let config = Config::default();
        let slots = declared(&config, &config.node_label("10.0.0.5"));
        assert_eq!(
            slots.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(),
            [
                "LunaLux (10.0.0.5).viewer.Viewer 1",
                "LunaLux (10.0.0.5).viewer.Viewer 2"
            ]
        );
    }

    #[test]
    fn the_declared_slots_are_the_settings_slots_in_order() {
        let mut config = Config::default();
        config.viewer.slots = vec!["Program".into(), "Confidence".into(), "Preview".into()];
        let slots = declared(&config, "Studio Mac");
        assert_eq!(
            slots.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["Program", "Confidence", "Preview"]
        );
        assert_eq!(slots[0].key, "viewer:Program");
    }

    #[test]
    fn a_key_round_trips_to_the_name_the_operator_typed() {
        for name in ["Left", "Viewer 1", "MultiviewTopLeft", "SDI 3/Ancillary"] {
            assert_eq!(name_of_key(&key_for(name)), Some(name));
        }
        // Not everything on this node is a viewer slot, and nothing else
        // may be shown as one.
        assert_eq!(name_of_key("sender:demo"), None);
    }
}
