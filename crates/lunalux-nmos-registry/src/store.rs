//! What the registry is holding, and when each part of it arrived.
//!
//! A registry is a store with three rules on it, and all three are here
//! rather than in either API so that the Registration and Query halves
//! cannot disagree about what is registered:
//!
//! 1. **Ids are unique across types.** IS-04 resource ids are UUIDs, so a
//!    second resource arriving under an id already in use is a mistake
//!    worth naming ([`StoreError::TypeConflict`]) rather than a silent
//!    overwrite of something else's identity.
//! 2. **A child cannot outlive its parent.** Removing a node removes its
//!    devices and everything under them, in the same breath. This is the
//!    R-35 lesson in a new place: a registry full of resources whose node
//!    is gone is worse than a registry with nothing in it, because a
//!    controller believes it.
//! 3. **A node is only registered for as long as it keeps saying so.** Its
//!    health is the moment it was last heard, refreshed by heartbeats and
//!    reported as a TAI second count; a node that stops is collected, a
//!    full expiry after it was last heard, along with its resources
//!    ([`Store::collect_garbage`]).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::timestamp::{Timestamp, UpdateClock};

/// The six IS-04 resource types a registry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// A machine, and the root of everything else it registers.
    Node,
    /// A logical device on a node — what senders and receivers belong to.
    Device,
    /// The origin of essence, before it is described as a flow.
    Source,
    /// Essence with a format: what a sender sends.
    Flow,
    /// A transmitter of a flow.
    Sender,
    /// A destination a controller can route a sender to.
    Receiver,
}

/// Every kind, in the order a node has to register them: a parent before
/// anything that names it.
pub const KINDS: [Kind; 6] = [
    Kind::Node,
    Kind::Device,
    Kind::Source,
    Kind::Flow,
    Kind::Sender,
    Kind::Receiver,
];

impl Kind {
    /// The singular name, as a registration's `type` field spells it.
    pub fn singular(self) -> &'static str {
        match self {
            Kind::Node => "node",
            Kind::Device => "device",
            Kind::Source => "source",
            Kind::Flow => "flow",
            Kind::Sender => "sender",
            Kind::Receiver => "receiver",
        }
    }

    /// The plural name, as the Query API's paths spell it.
    pub fn plural(self) -> &'static str {
        match self {
            Kind::Node => "nodes",
            Kind::Device => "devices",
            Kind::Source => "sources",
            Kind::Flow => "flows",
            Kind::Sender => "senders",
            Kind::Receiver => "receivers",
        }
    }

    /// Reads a registration's `type`.
    pub fn from_singular(name: &str) -> Option<Kind> {
        KINDS.into_iter().find(|kind| kind.singular() == name)
    }

    /// Reads a Query API path segment.
    pub fn from_plural(name: &str) -> Option<Kind> {
        KINDS.into_iter().find(|kind| kind.plural() == name)
    }

    /// The attribute naming this kind's containing resource, and the kind
    /// that attribute points at. `None` for a node, which contains itself.
    ///
    /// Only the *containing* resource is a parent here. A flow names a
    /// source and a sender names a flow, but neither is contained by it —
    /// both live in a device — and treating those references as parentage
    /// would refuse a node that registers its flows before its sources,
    /// which IS-04 nowhere forbids.
    fn parent(self) -> Option<(&'static str, Kind)> {
        match self {
            Kind::Node => None,
            Kind::Device => Some(("node_id", Kind::Node)),
            Kind::Source | Kind::Flow | Kind::Sender | Kind::Receiver => {
                Some(("device_id", Kind::Device))
            }
        }
    }
}

/// One registered resource, with everything the registry knows about it
/// that the resource itself does not say.
#[derive(Debug, Clone)]
pub struct Entry {
    /// What it is.
    pub kind: Kind,
    /// The resource exactly as its node registered it. Stored and served
    /// back verbatim: a registry that tidied a node's JSON would be
    /// serving a controller something no node ever said.
    pub data: Value,
    /// When *this registry* accepted it. Paging is defined on this, never
    /// on the resource's own `version`.
    pub updated: Timestamp,
    /// The id of the node this belongs to — itself, for a node.
    pub node_id: String,
    /// The id of the resource that contains it, if any.
    parent: Option<String>,
}

/// Why the store refused a registration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// The containing resource is not registered. IS-04 requires a node
    /// to register a parent before its children, and the registry says so
    /// rather than holding an orphan nobody can reach.
    #[error("there is no {parent_kind} registered with id {parent_id}")]
    MissingParent {
        /// What the registry went looking for.
        parent_kind: &'static str,
        /// The id the resource named.
        parent_id: String,
    },

    /// This id is already in use by a resource of a different type.
    #[error("id {id} is already registered as a {existing}")]
    TypeConflict {
        /// The id both resources claim.
        id: String,
        /// What is already registered under it.
        existing: &'static str,
    },
}

/// What a registration did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    /// It was not here before.
    Created,
    /// It was, and has been replaced.
    Updated,
}

/// Everything registered, and when.
#[derive(Debug, Default)]
pub struct Store {
    /// Keyed by id, which IS-04 makes unique across every type.
    resources: BTreeMap<String, Entry>,
    /// Node id to the moment of its last heartbeat, to the nanosecond.
    ///
    /// Held whole rather than as the TAI second IS-04 reports, because
    /// expiry is judged from it: in whole seconds a node heard just before
    /// a second boundary is a second old just after it, and a one-second
    /// expiry collected it milliseconds after it registered (TEST-02).
    health: BTreeMap<String, Timestamp>,
    clock: UpdateClock,
}

impl Store {
    /// An empty registry.
    pub fn new() -> Store {
        Store::default()
    }

    /// Registers or replaces `data`, which the caller has already checked
    /// is a well-formed resource of `kind` carrying `id`.
    ///
    /// Registering a node also starts its health clock, so a node that
    /// registers and then says nothing more is collected on the same
    /// schedule as one that stopped heartbeating later.
    pub fn register(
        &mut self,
        kind: Kind,
        id: &str,
        data: Value,
    ) -> Result<Registered, StoreError> {
        let parent = match kind.parent() {
            None => None,
            Some((attribute, parent_kind)) => {
                let parent_id = data
                    .get(attribute)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match self.resources.get(&parent_id) {
                    Some(entry) if entry.kind == parent_kind => Some(parent_id),
                    _ => {
                        return Err(StoreError::MissingParent {
                            parent_kind: parent_kind.singular(),
                            parent_id,
                        })
                    }
                }
            }
        };

        let outcome = match self.resources.get(id) {
            Some(existing) if existing.kind != kind => {
                return Err(StoreError::TypeConflict {
                    id: id.to_string(),
                    existing: existing.kind.singular(),
                })
            }
            Some(_) => Registered::Updated,
            None => Registered::Created,
        };

        let node_id = match kind {
            Kind::Node => id.to_string(),
            // Every non-node has a parent, and the parent was just proved
            // to be registered, so the node it belongs to is known.
            _ => parent
                .as_ref()
                .and_then(|parent| self.resources.get(parent))
                .map(|parent| parent.node_id.clone())
                .unwrap_or_default(),
        };

        // Registering a node is a statement that it is here, so it
        // refreshes health exactly as a heartbeat does. A node that
        // re-registers rather than heartbeating — which a node coming
        // back after a restart does — must not be collected out from
        // under itself twelve seconds later.
        if kind == Kind::Node {
            self.health.insert(id.to_string(), Timestamp::now());
        }

        self.resources.insert(
            id.to_string(),
            Entry {
                kind,
                data,
                updated: self.clock.stamp(),
                node_id,
                parent,
            },
        );
        Ok(outcome)
    }

    /// Removes a resource and everything contained by it.
    ///
    /// `false` when there was no such resource of that kind, which the
    /// Registration API answers with a 404.
    pub fn remove(&mut self, kind: Kind, id: &str) -> bool {
        match self.resources.get(id) {
            Some(entry) if entry.kind == kind => {}
            _ => return false,
        }
        self.remove_tree(id);
        true
    }

    /// Removes `id` and, transitively, everything whose parent chain
    /// reaches it.
    fn remove_tree(&mut self, id: &str) {
        let mut going = vec![id.to_string()];
        while let Some(id) = going.pop() {
            going.extend(
                self.resources
                    .iter()
                    .filter(|(_, entry)| entry.parent.as_deref() == Some(&id))
                    .map(|(child, _)| child.clone()),
            );
            self.resources.remove(&id);
            self.health.remove(&id);
        }
    }

    /// Records a heartbeat from a node, and reports the health it now has.
    ///
    /// `None` when no such node is registered — which is a 404 and not an
    /// invitation to create one, because a heartbeat carries no resource.
    pub fn heartbeat(&mut self, node_id: &str) -> Option<u64> {
        self.node_health_slot(node_id)?;
        let now = Timestamp::now();
        self.health.insert(node_id.to_string(), now);
        Some(now.seconds())
    }

    /// The health a node currently has, without refreshing it.
    pub fn health(&self, node_id: &str) -> Option<u64> {
        self.node_health_slot(node_id)?;
        self.health.get(node_id).map(|heard| heard.seconds())
    }

    /// `Some(())` only for an id that is a registered node.
    fn node_health_slot(&self, node_id: &str) -> Option<()> {
        match self.resources.get(node_id) {
            Some(entry) if entry.kind == Kind::Node => Some(()),
            _ => None,
        }
    }

    /// Removes every node whose last heartbeat is `expiry_seconds` or more
    /// behind now, together with everything it registered, and reports
    /// what went.
    ///
    /// Called before every request is answered rather than on a timer of
    /// its own: whoever asks the registry a question gets an answer about
    /// now, and a host with no clock thread is still correct.
    pub fn collect_garbage(&mut self, expiry_seconds: u64) -> Vec<String> {
        self.collect_garbage_at(Timestamp::now(), expiry_seconds)
    }

    /// [`Store::collect_garbage`], judged at `now`: a node has lapsed when
    /// a full `expiry_seconds` has passed since it was last heard, to the
    /// nanosecond.
    fn collect_garbage_at(&mut self, now: Timestamp, expiry_seconds: u64) -> Vec<String> {
        let expiry = u128::from(expiry_seconds) * 1_000_000_000;
        let lapsed: Vec<String> = self
            .health
            .iter()
            .filter(|(_, heard)| now.nanos_since(**heard) >= expiry)
            .map(|(node_id, _)| node_id.clone())
            .collect();
        for node_id in &lapsed {
            self.remove_tree(node_id);
        }
        lapsed
    }

    /// One resource, if it is registered under that kind.
    pub fn get(&self, kind: Kind, id: &str) -> Option<&Entry> {
        self.resources.get(id).filter(|entry| entry.kind == kind)
    }

    /// Every resource of one kind, **oldest update first**.
    ///
    /// Ascending because that is the order paging is defined in; the Query
    /// API reverses a page just before it answers, IS-04 responses being
    /// newest-first.
    pub fn list(&self, kind: Kind) -> Vec<&Entry> {
        let mut entries: Vec<&Entry> = self
            .resources
            .values()
            .filter(|entry| entry.kind == kind)
            .collect();
        entries.sort_by_key(|entry| entry.updated);
        entries
    }

    /// How many of each kind are registered — the one number a person
    /// watching a registry wants without reading any of it.
    pub fn counts(&self) -> [(Kind, usize); 6] {
        KINDS.map(|kind| {
            (
                kind,
                self.resources
                    .values()
                    .filter(|entry| entry.kind == kind)
                    .count(),
            )
        })
    }

    /// Every resource, in no particular order — for a host building a
    /// view of what is registered. The APIs use [`Store::list`], which
    /// puts one kind in paging order.
    pub fn all(&self) -> impl Iterator<Item = (&str, &Entry)> {
        self.resources
            .iter()
            .map(|(id, entry)| (id.as_str(), entry))
    }

    /// The most recent update time in the store, or the epoch when it is
    /// empty.
    pub fn most_recent_update(&self) -> Timestamp {
        self.resources
            .values()
            .map(|entry| entry.updated)
            .max()
            .unwrap_or(Timestamp::EPOCH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(id: &str) -> Value {
        json!({ "id": id, "label": "a node" })
    }

    fn child(id: &str, attribute: &str, parent: &str) -> Value {
        json!({ "id": id, "label": "a child", attribute: parent })
    }

    const NODE: &str = "aad9ed36-bfb9-400a-9890-a85da2e5842b";
    const DEVICE: &str = "3f30d310-681f-4533-b919-18b000de7716";
    const SENDER: &str = "414b3f12-fa4d-4af4-abaa-1fb2beeed59a";

    fn a_registered_node_with_a_device_and_a_sender() -> Store {
        let mut store = Store::new();
        store.register(Kind::Node, NODE, node(NODE)).unwrap();
        store
            .register(Kind::Device, DEVICE, child(DEVICE, "node_id", NODE))
            .unwrap();
        store
            .register(Kind::Sender, SENDER, child(SENDER, "device_id", DEVICE))
            .unwrap();
        store
    }

    #[test]
    fn registering_twice_updates_rather_than_duplicating() {
        let mut store = Store::new();
        assert_eq!(
            store.register(Kind::Node, NODE, node(NODE)),
            Ok(Registered::Created)
        );
        assert_eq!(
            store.register(Kind::Node, NODE, node(NODE)),
            Ok(Registered::Updated)
        );
        assert_eq!(store.list(Kind::Node).len(), 1);
    }

    /// The acceptance criterion's "a re-registering node reclaims its id
    /// without duplication", at the level the store owns.
    #[test]
    fn a_node_that_comes_back_reclaims_its_id_and_keeps_its_children_countable() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        store.register(Kind::Node, NODE, node(NODE)).unwrap();
        assert_eq!(store.list(Kind::Node).len(), 1);
        assert_eq!(store.list(Kind::Sender).len(), 1);
    }

    #[test]
    fn a_child_whose_parent_is_not_registered_is_refused_by_name() {
        let mut store = Store::new();
        let refusal = store
            .register(Kind::Device, DEVICE, child(DEVICE, "node_id", NODE))
            .expect_err("an orphan device");
        assert_eq!(
            refusal,
            StoreError::MissingParent {
                parent_kind: "node",
                parent_id: NODE.to_string(),
            }
        );
        assert!(refusal.to_string().contains(NODE), "{refusal}");
    }

    #[test]
    fn an_id_already_in_use_by_another_type_is_a_conflict_not_an_overwrite() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        let refusal = store
            .register(Kind::Source, DEVICE, child(DEVICE, "device_id", DEVICE))
            .expect_err("the device's id is taken");
        assert_eq!(
            refusal,
            StoreError::TypeConflict {
                id: DEVICE.to_string(),
                existing: "device",
            }
        );
        // And the device it collided with is untouched.
        assert!(store.get(Kind::Device, DEVICE).is_some());
    }

    /// Rule 2, and the reason it exists: nothing may be left pointing at a
    /// node that is gone.
    #[test]
    fn removing_a_node_removes_everything_under_it() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        assert!(store.remove(Kind::Node, NODE));
        for kind in KINDS {
            assert!(
                store.list(kind).is_empty(),
                "a {} survived its node",
                kind.singular()
            );
        }
        assert_eq!(store.health(NODE), None);
    }

    #[test]
    fn removing_a_device_removes_its_senders_and_leaves_the_node() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        assert!(store.remove(Kind::Device, DEVICE));
        assert!(store.list(Kind::Sender).is_empty());
        assert_eq!(store.list(Kind::Node).len(), 1);
    }

    #[test]
    fn removing_something_that_is_not_there_says_so() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        assert!(!store.remove(Kind::Node, DEVICE), "wrong kind for that id");
        assert!(!store.remove(Kind::Node, SENDER));
        assert!(store.remove(Kind::Node, NODE));
        assert!(!store.remove(Kind::Node, NODE), "already gone");
    }

    /// IS-04 counts a registration as a sign of life. Without this, a
    /// node that re-registers instead of heartbeating is collected
    /// mid-conversation.
    #[test]
    fn re_registering_a_node_refreshes_its_health_the_way_a_heartbeat_does() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        // Pretend the node registered long enough ago to be lapsing.
        store.health.insert(NODE.to_string(), Timestamp::EPOCH);
        store.register(Kind::Node, NODE, node(NODE)).unwrap();
        assert!(
            store.collect_garbage(12).is_empty(),
            "a node that just registered is not a node that has gone quiet"
        );
        assert_eq!(store.list(Kind::Sender).len(), 1);
    }

    #[test]
    fn only_a_registered_node_has_health() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        assert!(store.heartbeat(NODE).is_some());
        assert!(store.health(NODE).is_some());
        assert_eq!(store.heartbeat(DEVICE), None, "a device does not heartbeat");
        assert_eq!(store.heartbeat("not-here"), None);
    }

    #[test]
    fn a_node_that_stops_heartbeating_takes_its_resources_with_it() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        // Nothing has lapsed yet.
        assert!(store.collect_garbage(12).is_empty());
        assert_eq!(store.list(Kind::Sender).len(), 1);

        // An expiry of zero seconds is "anything not heard from this
        // instant", which is the shortest honest way to say "lapsed"
        // without making a test wait.
        assert_eq!(store.collect_garbage(0), vec![NODE.to_string()]);
        for kind in KINDS {
            assert!(store.list(kind).is_empty());
        }
    }

    /// OBS-11's gate flake, pinned: a one-second expiry judged in whole
    /// seconds collected a node heard at 100.999 s at 101.000 s — one
    /// millisecond later, before any heartbeat could have been due. Expiry
    /// is a full `expiry_seconds` since the node was heard, to the
    /// nanosecond, on whichever side of a second boundary that falls.
    #[test]
    fn expiry_is_a_full_interval_since_the_node_was_heard_not_a_second_boundary() {
        let at = |text: &str| Timestamp::parse(text).expect("a timestamp");
        let mut store = a_registered_node_with_a_device_and_a_sender();
        store.health.insert(NODE.to_string(), at("100:999000000"));

        for not_yet in ["101:0", "101:1000000", "101:998999999"] {
            assert!(
                store.collect_garbage_at(at(not_yet), 1).is_empty(),
                "a node heard at 100:999000000 lapsed at {not_yet}, under a second later"
            );
        }
        assert_eq!(store.list(Kind::Sender).len(), 1);

        assert_eq!(
            store.collect_garbage_at(at("101:999000000"), 1),
            vec![NODE.to_string()],
            "a full second after it was heard, it has lapsed"
        );
        assert!(store.list(Kind::Sender).is_empty());
    }

    #[test]
    fn resources_are_listed_oldest_update_first_whatever_order_they_arrived() {
        let mut store = a_registered_node_with_a_device_and_a_sender();
        let second = "d51d7cc7-9a84-4e5b-a2a3-49d5db61a67a";
        store
            .register(Kind::Sender, second, child(second, "device_id", DEVICE))
            .unwrap();
        store
            .register(Kind::Sender, SENDER, child(SENDER, "device_id", DEVICE))
            .unwrap();
        let order: Vec<&str> = store
            .list(Kind::Sender)
            .iter()
            .map(|entry| entry.data["id"].as_str().unwrap())
            .collect();
        assert_eq!(order, vec![second, SENDER], "an update is a new position");
    }

    #[test]
    fn a_resource_is_stored_exactly_as_it_was_registered() {
        let mut store = Store::new();
        let data = json!({ "id": NODE, "label": "a node", "tags": { "host": ["mac"] } });
        store.register(Kind::Node, NODE, data.clone()).unwrap();
        assert_eq!(store.get(Kind::Node, NODE).unwrap().data, data);
    }

    #[test]
    fn counts_say_what_is_held_without_reading_it() {
        let store = a_registered_node_with_a_device_and_a_sender();
        let counts: Vec<(Kind, usize)> = store.counts().into_iter().collect();
        assert_eq!(
            counts,
            vec![
                (Kind::Node, 1),
                (Kind::Device, 1),
                (Kind::Source, 0),
                (Kind::Flow, 0),
                (Kind::Sender, 1),
                (Kind::Receiver, 0),
            ]
        );
    }

    #[test]
    fn the_names_are_the_ones_the_two_apis_spell() {
        assert_eq!(Kind::from_singular("sender"), Some(Kind::Sender));
        assert_eq!(Kind::from_plural("senders"), Some(Kind::Sender));
        assert_eq!(Kind::from_singular("senders"), None);
        assert_eq!(Kind::from_plural("sender"), None);
        assert_eq!(Kind::from_plural("subscriptions"), None);
    }
}
