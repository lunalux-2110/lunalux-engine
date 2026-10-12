//! What a controller last put on air here, across a restart of the host.
//!
//! ADR 0022's 2026-09-23 addendum §2: *a host restart does not change what
//! is on air.* Before N-07 a Bench update or crash brought the node back
//! with every receiver inactive; each OBS source that re-attached was told
//! "not receiving" by its resync and obeyed, and on air went black.
//!
//! So the node keeps, per resource key, **the last activation a controller
//! made** that left the resource on — and when that key is registered
//! again after a restart, makes the same activation again. The state
//! crosses exactly as a controller's own PATCH would have sent it, through
//! the same staged-then-active path (`NodeRegistry::restore_receiver`), so nothing
//! about a restored receiver differs from one a controller routed a moment
//! ago.
//!
//! # What is remembered, and what is not
//!
//! Only what a **controller** did: an activation through IS-05, immediate,
//! scheduled or bulk. Not what a host reported on its own — a viewer
//! window closed, a generator that stopped — because a host shutting down
//! reports exactly those things: its windows close and its generators stop
//! as it exits, and a memory that believed them would be emptied by the
//! very restart it exists for.
//!
//! A resource **removed** from the node is forgotten: removal is the
//! operator (or the app on the operator's behalf) saying this destination
//! is gone — a slot deleted, an OBS source deleted or switched to its
//! hand-set SDP (addendum §1). A source that comes back from any of those
//! is new, and is not force-restored to a route it left.
//!
//! A resource whose **application left** is not removed in that sense
//! (addendum §3, N-08): an app that quit, crashed or stopped renewing its
//! lease takes its resources off the node, but what a controller had them
//! doing is kept, and the same key registered again is routed again —
//! exactly as it is after a restart of the host. `Node::receiver_left`
//! and `Node::sender_left` are that path; `remove_*` is the other.
//!
//! A key that never comes back is **aged out**: an entry not seen
//! registered for [`FORGET_AFTER`] is dropped.
//!
//! # The file
//!
//! JSON, beside the identity file and named after it (`<identity>.active.json`),
//! because an entry carries a whole stream description. It is small — one
//! entry per resource a controller has on air — and it is state, not
//! evidence: deleting it means "come back with nothing routed", which is
//! exactly what every restart meant before this existed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::connection::{ConnectionState, SenderConnectionState, AUTO};

/// How long a remembered route waits for its resource to come back.
///
/// Long enough for anything a person would call "a restart" — an update, a
/// crash, a machine rebooted over a weekend with OBS opened on Monday — and
/// short enough that a source deleted for good does not sit in the file
/// for ever. A hardware receiver keeps its route through any power cycle;
/// a week is this node's version of "any", bounded.
pub(crate) const FORGET_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How often a running node marks what is still registered as seen.
///
/// A route on air for a month without a restart must not look a month old
/// the day the host does restart, so the node refreshes it while it runs.
pub(crate) const REFRESH_EVERY: Duration = Duration::from_secs(60 * 60);

/// Seconds since the epoch, the only clock this file needs.
pub(crate) fn wall_clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// The file name for the identity file at `identity`.
pub(crate) fn path_beside(identity: &Path) -> PathBuf {
    let stem = identity
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "nmos-node-state".to_string());
    identity.with_file_name(format!("{stem}.active.json"))
}

#[derive(Debug, Clone, PartialEq)]
struct Remembered {
    /// When this key was last registered, in seconds since the epoch.
    seen: u64,
    /// The staged document that puts it back: what a controller would
    /// PATCH, with an immediate activation.
    patch: Value,
}

/// The remembered activations, and where they are kept.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    path: Option<PathBuf>,
    receivers: BTreeMap<String, Remembered>,
    senders: BTreeMap<String, Remembered>,
    warnings: Vec<String>,
    refreshed: u64,
}

impl Memory {
    /// Reads the file at `path` (none: remember for this process only), and
    /// drops what has waited longer than [`FORGET_AFTER`] as of `now`.
    ///
    /// Never fails. A file that cannot be read is a warning and an empty
    /// memory — the same thing every restart was before N-07.
    pub(crate) fn open(path: Option<PathBuf>, now: u64) -> Self {
        let mut memory = Self {
            path,
            refreshed: now,
            ..Self::default()
        };
        let Some(path) = memory.path.clone() else {
            return memory;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return memory,
            Err(e) => {
                memory.warnings.push(format!(
                    "{} could not be read ({e}), so nothing a controller had routed here comes \
                     back on its own after this restart.",
                    path.display()
                ));
                return memory;
            }
        };
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            memory.warnings.push(format!(
                "{} is not readable JSON, so nothing a controller had routed here comes back on \
                 its own after this restart. It will be rewritten.",
                path.display()
            ));
            return memory;
        };
        memory.receivers = read_section(&document, "receivers");
        memory.senders = read_section(&document, "senders");

        let before = memory.receivers.len() + memory.senders.len();
        let stale = |entry: &Remembered| now.saturating_sub(entry.seen) > FORGET_AFTER.as_secs();
        memory.receivers.retain(|_, entry| !stale(entry));
        memory.senders.retain(|_, entry| !stale(entry));
        if memory.receivers.len() + memory.senders.len() != before {
            memory.save();
        }
        memory
    }

    /// Anything that went wrong reading or writing the file.
    pub(crate) fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Records a receiver a controller has just activated: remembered if
    /// it is on, forgotten if the controller turned it off.
    pub(crate) fn receiver_activated(&mut self, key: &str, active: &ConnectionState, now: u64) {
        let changed = if active.master_enable {
            let entry = Remembered {
                seen: now,
                patch: receiver_patch(active),
            };
            self.receivers.insert(key.to_string(), entry.clone()) != Some(entry)
        } else {
            self.receivers.remove(key).is_some()
        };
        if changed {
            self.save();
        }
    }

    /// The sender half of [`Memory::receiver_activated`].
    pub(crate) fn sender_activated(&mut self, key: &str, active: &SenderConnectionState, now: u64) {
        let changed = if active.master_enable {
            let entry = Remembered {
                seen: now,
                patch: sender_patch(active),
            };
            self.senders.insert(key.to_string(), entry.clone()) != Some(entry)
        } else {
            self.senders.remove(key).is_some()
        };
        if changed {
            self.save();
        }
    }

    /// A receiver has been taken off the node on purpose.
    pub(crate) fn receiver_removed(&mut self, key: &str) {
        if self.receivers.remove(key).is_some() {
            self.save();
        }
    }

    /// A sender has been taken off the node on purpose.
    pub(crate) fn sender_removed(&mut self, key: &str) {
        if self.senders.remove(key).is_some() {
            self.save();
        }
    }

    /// A resource has left the node because its application went away
    /// (N-08): what a controller had it doing is kept, and its week starts
    /// now — the last moment it was on the node — rather than at the last
    /// hourly refresh. Written at once, so a host that stops before the
    /// application returns still has it.
    pub(crate) fn left(&mut self, key: &str, now: u64) {
        let mut changed = false;
        for section in [&mut self.receivers, &mut self.senders] {
            if let Some(entry) = section.get_mut(key) {
                changed |= entry.seen != now;
                entry.seen = now;
            }
        }
        if changed {
            self.save();
        }
    }

    /// The activation that puts this receiver back, if a controller had it
    /// on when the host last stopped.
    pub(crate) fn receiver(&self, key: &str) -> Option<&Value> {
        self.receivers.get(key).map(|entry| &entry.patch)
    }

    /// The activation that puts this sender back.
    pub(crate) fn sender(&self, key: &str) -> Option<&Value> {
        self.senders.get(key).map(|entry| &entry.patch)
    }

    /// Once every [`REFRESH_EVERY`]: marks every remembered key that is
    /// registered now as seen now, and drops those that have not been seen
    /// for [`FORGET_AFTER`]. `registered` says whether a key is on the node.
    pub(crate) fn tend(
        &mut self,
        now: u64,
        receiver_registered: impl Fn(&str) -> bool,
        sender_registered: impl Fn(&str) -> bool,
    ) {
        if now.saturating_sub(self.refreshed) < REFRESH_EVERY.as_secs() {
            return;
        }
        self.refreshed = now;
        let forget = FORGET_AFTER.as_secs();
        let tend = |section: &mut BTreeMap<String, Remembered>,
                    registered: &dyn Fn(&str) -> bool| {
            section.retain(|key, entry| {
                if registered(key) {
                    entry.seen = now;
                }
                now.saturating_sub(entry.seen) <= forget
            });
        };
        tend(&mut self.receivers, &receiver_registered);
        tend(&mut self.senders, &sender_registered);
        self.save();
    }

    /// A key that has come back: seen now, so it does not age out while it
    /// is on the node. Not written on its own — the next write carries it.
    pub(crate) fn seen(&mut self, key: &str, now: u64) {
        if let Some(entry) = self.receivers.get_mut(key) {
            entry.seen = now;
        }
        if let Some(entry) = self.senders.get_mut(key) {
            entry.seen = now;
        }
    }

    /// Writes the file: to a temporary beside it, then renamed over it, so
    /// a crash mid-write leaves the old file rather than half a new one.
    fn save(&mut self) {
        let Some(path) = &self.path else {
            return;
        };
        let section = |entries: &BTreeMap<String, Remembered>| -> Value {
            Value::Object(
                entries
                    .iter()
                    .map(|(key, entry)| {
                        (
                            key.clone(),
                            json!({ "seen": entry.seen, "activation": entry.patch }),
                        )
                    })
                    .collect::<Map<String, Value>>(),
            )
        };
        let document = json!({
            "about": "What a controller last had on air on this machine's NMOS node, so a \
                      restart of its host brings it back. Safe to delete: the next start then \
                      comes back with nothing routed.",
            "receivers": section(&self.receivers),
            "senders": section(&self.senders),
        });
        let text = match serde_json::to_string_pretty(&document) {
            Ok(text) => text + "\n",
            Err(_) => return,
        };
        let temporary = path.with_extension("json.tmp");
        let written =
            std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, path));
        if let Err(e) = written {
            let warning = format!(
                "{} could not be written ({e}), so what is on air here may not come back on its \
                 own after a restart.",
                path.display()
            );
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
    }
}

/// Moves remembered activations from one resource key to another, in the
/// file at `path`, for [`crate::Identity::migrate_keys`].
///
/// `moves` are identity-file keys (`receiver:<key>`, `sender:<key>`);
/// anything else — `source:`, `flow:` — has no route to carry and is
/// skipped. Nothing under `from` does nothing; an entry already under `to`
/// wins. Written once, and only when something moved, so a machine with
/// no memory file does not grow one here.
pub(crate) fn migrate_keys(path: &Path, moves: &[(String, String)]) {
    let mut memory = Memory::open(Some(path.to_path_buf()), wall_clock());
    let mut changed = false;
    for (from, to) in moves {
        for (prefix, section) in [
            ("receiver:", &mut memory.receivers),
            ("sender:", &mut memory.senders),
        ] {
            let (Some(from), Some(to)) = (from.strip_prefix(prefix), to.strip_prefix(prefix))
            else {
                continue;
            };
            if section.contains_key(to) {
                continue;
            }
            if let Some(entry) = section.remove(from) {
                section.insert(to.to_string(), entry);
                changed = true;
            }
        }
    }
    if changed {
        memory.save();
    }
}

fn read_section(document: &Value, name: &str) -> BTreeMap<String, Remembered> {
    document
        .get(name)
        .and_then(Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(key, entry)| {
                    let seen = entry.get("seen")?.as_u64()?;
                    let patch = entry.get("activation")?.clone();
                    patch
                        .is_object()
                        .then(|| (key.clone(), Remembered { seen, patch }))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A receiver's active document as the PATCH that recreates it.
///
/// Its `interface_ip` goes back to `"auto"`: which address this machine
/// joins from is the machine's to decide on the day, and a restart is
/// exactly when that may have changed.
fn receiver_patch(active: &ConnectionState) -> Value {
    let mut document = active.to_json();
    if let Some(object) = document.as_object_mut() {
        object.insert(
            "activation".into(),
            json!({ "mode": "activate_immediate", "requested_time": null }),
        );
        if let Some(leg) = object
            .get_mut("transport_params")
            .and_then(Value::as_array_mut)
            .and_then(|legs| legs.first_mut())
            .and_then(Value::as_object_mut)
        {
            leg.insert("interface_ip".into(), json!(AUTO));
        }
    }
    document
}

/// A sender's active document as the PATCH that recreates it — whether it
/// is on, and for whom. Where it sends is not remembered: that is its own
/// transport file's to say, and it is the sender that came back that
/// knows it.
fn sender_patch(active: &SenderConnectionState) -> Value {
    json!({
        "receiver_id": active.receiver_id.map(|id| json!(id.to_string())).unwrap_or(Value::Null),
        "master_enable": active.master_enable,
        "activation": { "mode": "activate_immediate", "requested_time": null },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{Identity, STATE_FILE_NAME};
    use crate::resource::{NodeConfig, NodeInterface, ReceiverRegistration, SenderRegistration};
    use crate::Node;

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.2\r\n\
        s=SDI 1\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.10.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    /// A directory of this test's own, emptied first.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-nmos-node-memory-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One start of the host: a node over the state files in `dir`, with
    /// the receiver an OBS source registers.
    fn start(dir: &Path) -> Node {
        let node = node_over(Identity::open(dir.join(STATE_FILE_NAME)));
        node.register_receiver(&receiver()).unwrap();
        node
    }

    /// The host's node over `identity`, with nothing registered yet.
    fn node_over(identity: Identity) -> Node {
        Node::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "10.0.0.100".into(),
                port: 7811,
                interfaces: vec![NodeInterface::from_mac("en7", [1, 2, 3, 4, 5, 6])],
                ..NodeConfig::default()
            },
            identity,
        )
    }

    fn receiver() -> ReceiverRegistration {
        ReceiverRegistration {
            key: "obs-studio:program".into(),
            label: "Program".into(),
            description: "An OBS source".into(),
            interface_bindings: vec!["en7".into()],

            media_types: Vec::new(),
            max_udp: None,
        }
    }

    fn standing_sender() -> SenderRegistration {
        SenderRegistration {
            key: "obs-studio:output".into(),
            label: "OBS output".into(),
            description: String::new(),
            sdp: SDP.to_string(),
            interface_bindings: vec!["en7".into()],
            controllable: true,
        }
    }

    fn receiver_id(node: &Node) -> String {
        let answer = node.respond("GET", "/x-nmos/connection/v1.1/single/receivers", None);
        let listed: Value = serde_json::from_str(&answer.response.body).unwrap();
        listed[0]
            .as_str()
            .unwrap()
            .trim_end_matches('/')
            .to_string()
    }

    /// What a controller does to route a receiver: a transport file and
    /// an immediate activation.
    fn route(node: &Node, on: bool) {
        let id = receiver_id(node);
        let body = json!({
            "sender_id": "3f1c4a8e-9d2b-4c7e-8a6f-1b2c3d4e5f60",
            "master_enable": on,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        });
        let answer = node.respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            Some(&body.to_string()),
        );
        assert_eq!(answer.response.status, 200, "{}", answer.response.body);
    }

    fn active(node: &Node) -> Value {
        let id = receiver_id(node);
        let answer = node.respond(
            "GET",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/active"),
            None,
        );
        serde_json::from_str(&answer.response.body).unwrap()
    }

    #[test]
    fn a_routed_receiver_is_routed_again_after_a_restart() {
        let dir = scratch("routed");
        let before = {
            let node = start(&dir);
            route(&node, true);
            assert!(node.receiver_states()[0].receiving);
            active(&node)
        };

        // The host is gone and back: a new node, the same files, the same
        // client registering the same key.
        let node = start(&dir);
        let changes = node.due_activations();
        assert_eq!(
            changes.len(),
            1,
            "the host is handed the restored route to carry out"
        );
        assert!(changes[0].receiving);
        assert_eq!(changes[0].sdp.as_deref(), Some(SDP));
        assert_eq!(changes[0].destination, Some(("239.10.10.1".into(), 5004)));
        assert!(
            node.receiver_states()[0].receiving,
            "and a resync says receiving"
        );

        let after = active(&node);
        for field in ["sender_id", "master_enable", "transport_file"] {
            assert_eq!(after[field], before[field], "{field} survives the restart");
        }
        assert_eq!(
            after["transport_params"][0]["multicast_ip"],
            before["transport_params"][0]["multicast_ip"]
        );
        // Handed over once, like any activation.
        assert!(node.due_activations().is_empty());
    }

    /// V-06: a host that re-keys a receiver (Bench's viewer slot becoming
    /// a Viewer window) moves its id with `Identity::migrate_keys`, and the
    /// route a controller made moves with it — the same UUID, routed again
    /// on its first registration under the new key.
    #[test]
    fn a_rekeyed_receiver_keeps_its_id_and_its_route() {
        let dir = scratch("rekeyed");
        let before = {
            let node = start(&dir);
            route(&node, true);
            receiver_id(&node)
        };

        let mut identity = Identity::open(dir.join(STATE_FILE_NAME));
        let moved = identity.migrate_keys(&[(
            "receiver:obs-studio:program".to_string(),
            "receiver:lunalux-viewer:window/1".to_string(),
        )]);
        assert_eq!(moved, 1);
        let node = node_over(identity);
        node.register_receiver(&ReceiverRegistration {
            key: "lunalux-viewer:window/1".into(),
            ..receiver()
        })
        .unwrap();
        // Asked before anything reads the node over its API, which
        // would carry the restored activation out itself.
        let changes = node.due_activations();
        assert_eq!(changes.len(), 1, "routed again under its new key");
        assert_eq!(changes[0].key, "lunalux-viewer:window/1");
        assert_eq!(changes[0].sdp.as_deref(), Some(SDP));
        assert_eq!(receiver_id(&node), before, "the same resource");

        // Nothing is left under the old key to route a newcomer.
        let text = std::fs::read_to_string(path_beside(&dir.join(STATE_FILE_NAME))).unwrap();
        assert!(!text.contains("obs-studio:program"), "{text}");
    }

    /// A key whose id did not move (the new key already had one) does not
    /// take the old key's route either: that route was made to a different
    /// resource.
    #[test]
    fn a_route_does_not_move_onto_a_resource_that_already_had_an_id() {
        let dir = scratch("rekey-refused");
        {
            let node = start(&dir);
            route(&node, true);
        }
        let mut identity = Identity::open(dir.join(STATE_FILE_NAME));
        identity.id_for("receiver:lunalux-viewer:window/1");
        let moved = identity.migrate_keys(&[(
            "receiver:obs-studio:program".to_string(),
            "receiver:lunalux-viewer:window/1".to_string(),
        )]);
        assert_eq!(moved, 0);
        let node = node_over(identity);
        node.register_receiver(&ReceiverRegistration {
            key: "lunalux-viewer:window/1".into(),
            ..receiver()
        })
        .unwrap();
        assert!(node.due_activations().is_empty());
    }

    #[test]
    fn a_host_shutting_its_windows_does_not_unroute_anything() {
        // What a host reports as it exits — its viewer windows closing —
        // is not a controller unrouting. The route comes back.
        let dir = scratch("closed");
        {
            let node = start(&dir);
            route(&node, true);
            node.receiver_closed("obs-studio:program");
        }
        let node = start(&dir);
        assert!(node.due_activations()[0].receiving);
    }

    #[test]
    fn a_receiver_a_controller_turned_off_stays_off() {
        let dir = scratch("off");
        {
            let node = start(&dir);
            route(&node, true);
            route(&node, false);
        }
        let node = start(&dir);
        assert!(node.due_activations().is_empty());
        assert!(!node.receiver_states()[0].receiving);
    }

    #[test]
    fn a_receiver_taken_off_the_node_does_not_come_back_routed() {
        // An OBS source switched to its hand-set SDP withdraws its
        // receiver (ADR 0022 addendum §1). Back in NMOS mode — in this run
        // or after a restart — it is not force-restored to a route it left.
        let dir = scratch("removed");
        {
            let node = start(&dir);
            route(&node, true);
            assert!(node.remove_receiver("obs-studio:program"));
            node.register_receiver(&receiver()).unwrap();
            assert!(node.due_activations().is_empty(), "not in the same run");
        }
        let node = start(&dir);
        assert!(node.due_activations().is_empty(), "nor after a restart");
    }

    /// N-08: an app that left — quit, crashed, lease run out — is not a
    /// resource removed. Its route is kept, in this run and across a
    /// restart of the host while it is away.
    #[test]
    fn a_receiver_whose_app_left_is_routed_again_when_it_returns() {
        let dir = scratch("left");
        {
            let node = start(&dir);
            route(&node, true);
            // Off the wire first, then off the node, as the service does.
            node.receiver_closed("obs-studio:program");
            assert!(node.receiver_left("obs-studio:program"));
            assert!(node.receiver_states().is_empty(), "off the node");
            node.register_receiver(&receiver()).unwrap();
            let changes = node.due_activations();
            assert_eq!(changes.len(), 1, "back in the same run: routed again");
            assert!(changes[0].receiving);
            assert_eq!(changes[0].sdp.as_deref(), Some(SDP));
            // And away again, with the host restarting before it returns.
            node.receiver_closed("obs-studio:program");
            node.receiver_left("obs-studio:program");
        }
        let node = start(&dir);
        let changes = node.due_activations();
        assert_eq!(changes.len(), 1, "and after a restart of the host");
        assert!(changes[0].receiving);
    }

    #[test]
    fn a_sender_whose_app_left_is_started_again_when_it_returns() {
        let dir = scratch("sender-left");
        let node = start(&dir);
        node.register_sender(&standing_sender()).unwrap();
        let answer = node.respond("GET", "/x-nmos/connection/v1.1/single/senders", None);
        let listed: Value = serde_json::from_str(&answer.response.body).unwrap();
        let id = listed[0]
            .as_str()
            .unwrap()
            .trim_end_matches('/')
            .to_string();
        let answer = node.respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } })
                    .to_string(),
            ),
        );
        assert_eq!(answer.response.status, 200, "{}", answer.response.body);
        node.sender_transmitting("obs-studio:output", false);
        assert!(node.sender_left("obs-studio:output"));
        assert!(node.sender_states().is_empty());

        node.register_sender(&standing_sender()).unwrap();
        let changes = node.due_sender_activations();
        assert_eq!(changes.len(), 1);
        assert!(changes[0].transmitting);
    }

    /// Leaving starts the week: a source away for six days after a month on
    /// air still comes back routed, because it was seen the moment it left.
    #[test]
    fn a_route_is_aged_from_when_its_app_left() {
        let mut memory = Memory::open(None, 1_000);
        let mut state = crate::connection::idle("10.0.0.100");
        state.master_enable = true;
        memory.receiver_activated("k", &state, 1_000);
        // Fifty-nine minutes into an hour between refreshes, a month on.
        let left = 1_000 + 30 * 24 * 60 * 60;
        memory.left("k", left);
        memory.tend(left + FORGET_AFTER.as_secs() - 60, |_| false, |_| false);
        assert!(memory.receiver("k").is_some(), "kept for its whole week");
        // The next hourly refresh, now past the week.
        memory.tend(
            left + FORGET_AFTER.as_secs() - 60 + REFRESH_EVERY.as_secs(),
            |_| false,
            |_| false,
        );
        assert!(memory.receiver("k").is_none(), "and let go after it");
    }

    /// N-28, ADR 0022: the machine's names change, its ids do not. A node
    /// that was `LunaLux (10.0.0.100)`, with a window and a pattern whose
    /// labels started with it, restarts as `the-brain` with labels that
    /// lead with the host. Every id is the one a controller saved, and
    /// every route it made is carried out again — the start path.
    #[test]
    fn a_relabelled_machine_keeps_every_id_and_every_route_across_a_restart() {
        let dir = scratch("relabel-start");
        let old_window = ReceiverRegistration {
            label: "viewer.Program".into(),
            ..receiver()
        };
        let old_pattern = SenderRegistration {
            label: "LunaLux (10.0.0.100).Pattern 1".into(),
            ..standing_sender()
        };
        let (node_id, receiver_before, sender_before) = {
            let node = node_called(&dir, "LunaLux (10.0.0.100)");
            node.register_receiver(&old_window).unwrap();
            node.register_sender(&old_pattern).unwrap();
            route(&node, true);
            let sender = sender_id(&node);
            enable_sender(&node, &sender);
            node.sender_transmitting("obs-studio:output", false);
            (
                self_document(&node)["id"].clone(),
                receiver_id(&node),
                sender,
            )
        };

        let node = node_called(&dir, "the-brain");
        node.register_receiver(&ReceiverRegistration {
            label: "the-brain · Viewer · Program".into(),
            ..receiver()
        })
        .unwrap();
        node.register_sender(&SenderRegistration {
            label: "the-brain · Pattern 1".into(),
            ..standing_sender()
        })
        .unwrap();
        // Asked before anything reads the node over its API, which would
        // carry the restored activations out itself.
        let routes = node.due_activations();
        let starts = node.due_sender_activations();

        assert_eq!(self_document(&node)["id"], node_id, "the same node");
        assert_eq!(self_document(&node)["label"], "the-brain");
        assert_eq!(receiver_id(&node), receiver_before, "the same window");
        assert_eq!(sender_id(&node), sender_before, "the same pattern");
        assert_eq!(routes.len(), 1, "the window is routed again");
        assert_eq!(routes[0].sdp.as_deref(), Some(SDP));
        assert_eq!(starts.len(), 1, "the pattern is started again");
        assert!(starts[0].transmitting);
        assert_eq!(
            node.receiver_states()[0].label,
            "the-brain · Viewer · Program"
        );
        assert_eq!(node.sender_states()[0].label, "the-brain · Pattern 1");
    }

    /// N-28, the patch path: a resource relabelled while it is routed —
    /// an app re-registering its key with the host-first label — is a
    /// version bump and nothing else. The route a controller made is still
    /// the active one, nothing is re-activated, and the sender is still on.
    #[test]
    fn a_routed_resource_relabelled_in_place_keeps_its_route() {
        let dir = scratch("relabel-patch");
        let node = node_called(&dir, "the-brain");
        node.register_receiver(&ReceiverRegistration {
            label: "viewer.Program".into(),
            ..receiver()
        })
        .unwrap();
        node.register_sender(&standing_sender()).unwrap();
        route(&node, true);
        let sender = sender_id(&node);
        enable_sender(&node, &sender);
        let routed = active(&node);
        let receiver_before = receiver_document(&node);
        assert!(node.due_activations().is_empty());

        node.register_receiver(&ReceiverRegistration {
            label: "the-brain · Viewer · Program".into(),
            ..receiver()
        })
        .unwrap();
        node.register_sender(&SenderRegistration {
            label: "the-brain · OBS output".into(),
            ..standing_sender()
        })
        .unwrap();

        let receiver_after = receiver_document(&node);
        assert_eq!(receiver_after["id"], receiver_before["id"]);
        assert_eq!(receiver_after["label"], "the-brain · Viewer · Program");
        assert_ne!(
            receiver_after["version"], receiver_before["version"],
            "a new label is a new version"
        );
        let after = active(&node);
        for field in ["sender_id", "master_enable", "transport_file"] {
            assert_eq!(after[field], routed[field], "{field} survives the relabel");
        }
        assert!(node.receiver_states()[0].receiving);
        assert!(node.due_activations().is_empty(), "nothing is re-activated");
        assert_eq!(sender_id(&node), sender);
        assert!(
            node.sender_states()[0].transmitting,
            "the sender is still on"
        );
        assert!(node.due_sender_activations().is_empty());
    }

    /// One start of a host whose node is called `label`, over the state
    /// files in `dir`, with nothing registered yet.
    fn node_called(dir: &Path, label: &str) -> Node {
        Node::new(
            NodeConfig {
                label: label.into(),
                host: "10.0.0.100".into(),
                port: 7811,
                interfaces: vec![NodeInterface::from_mac("en7", [1, 2, 3, 4, 5, 6])],
                ..NodeConfig::default()
            },
            Identity::open(dir.join(STATE_FILE_NAME)),
        )
    }

    fn self_document(node: &Node) -> Value {
        let answer = node.read("/x-nmos/node/v1.3/self");
        serde_json::from_str(&answer.body).unwrap()
    }

    fn receiver_document(node: &Node) -> Value {
        let answer = node.read("/x-nmos/node/v1.3/receivers");
        let listed: Value = serde_json::from_str(&answer.body).unwrap();
        listed[0].clone()
    }

    fn sender_id(node: &Node) -> String {
        let answer = node.respond("GET", "/x-nmos/connection/v1.1/single/senders", None);
        let listed: Value = serde_json::from_str(&answer.response.body).unwrap();
        listed[0]
            .as_str()
            .unwrap()
            .trim_end_matches('/')
            .to_string()
    }

    fn enable_sender(node: &Node, id: &str) {
        let answer = node.respond(
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } })
                    .to_string(),
            ),
        );
        assert_eq!(answer.response.status, 200, "{}", answer.response.body);
        // What the host does with a controller's start: says it is on.
        for change in node.due_sender_activations() {
            node.sender_transmitting(&change.key, change.transmitting);
        }
    }

    #[test]
    fn a_controller_started_sender_is_started_again_after_a_restart() {
        let dir = scratch("sender");
        {
            let node = start(&dir);
            node.register_sender(&standing_sender()).unwrap();
            let answer = node.respond("GET", "/x-nmos/connection/v1.1/single/senders", None);
            let listed: Value = serde_json::from_str(&answer.response.body).unwrap();
            let id = listed[0]
                .as_str()
                .unwrap()
                .trim_end_matches('/')
                .to_string();
            let answer = node.respond(
                "PATCH",
                &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
                Some(&json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } }).to_string()),
            );
            assert_eq!(answer.response.status, 200, "{}", answer.response.body);
            // The generator stopping as the host exits is the host's
            // report, not a controller's stop.
            node.sender_transmitting("obs-studio:output", false);
        }
        let node = start(&dir);
        node.register_sender(&standing_sender()).unwrap();
        let changes = node.due_sender_activations();
        assert_eq!(changes.len(), 1);
        assert!(changes[0].transmitting);
        assert!(node.sender_states()[0].transmitting);
    }

    /// N-22: the operator's Stop is the one host report a controller's
    /// remembered start does not outlive. A controller turned it on, the
    /// operator turned it off, the host restarted: it stays off. And a
    /// replay already queued by a launch's registration is dropped too —
    /// the engine stops a row that is not in its own list before the first
    /// tick carries anything out.
    #[test]
    fn a_sender_the_operator_stopped_is_not_started_again_by_a_remembered_controller() {
        let dir = scratch("sender-stopped");
        let enable = |node: &Node| {
            let answer = node.respond("GET", "/x-nmos/connection/v1.1/single/senders", None);
            let listed: Value = serde_json::from_str(&answer.response.body).unwrap();
            let id = listed[0]
                .as_str()
                .unwrap()
                .trim_end_matches('/')
                .to_string();
            let answer = node.respond(
                "PATCH",
                &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
                Some(&json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } }).to_string()),
            );
            assert_eq!(answer.response.status, 200, "{}", answer.response.body);
        };
        {
            let node = start(&dir);
            node.register_sender(&standing_sender()).unwrap();
            enable(&node);
            assert!(node.sender_stopped("obs-studio:output"));
            assert!(!node.sender_states()[0].transmitting, "off the wire now");
        }
        let node = start(&dir);
        node.register_sender(&standing_sender()).unwrap();
        assert!(
            node.due_sender_activations().is_empty(),
            "and after a restart"
        );
        assert!(!node.sender_states()[0].transmitting);

        // A controller that says so now still starts it.
        enable(&node);
        assert!(node.sender_states()[0].transmitting);
        drop(node);

        // Remembered again: a restart queues its replay, and a Stop before
        // the first tick drops the queued replay with the memory.
        let node = start(&dir);
        node.register_sender(&standing_sender()).unwrap();
        assert!(node.sender_stopped("obs-studio:output"));
        assert!(
            node.due_sender_activations().is_empty(),
            "the queued replay went too"
        );
        assert!(!node.sender_states()[0].transmitting);
        assert!(
            !node.sender_stopped("obs-studio:output"),
            "nothing left to do"
        );
        assert!(!node.sender_stopped("not-a-sender"));
    }

    #[test]
    fn a_route_whose_resource_never_comes_back_is_let_go_after_a_week() {
        let dir = scratch("aged");
        {
            let node = start(&dir);
            route(&node, true);
        }
        let file = path_beside(&dir.join(STATE_FILE_NAME));
        let mut document: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let old = wall_clock() - FORGET_AFTER.as_secs() - 60;
        document["receivers"]["obs-studio:program"]["seen"] = json!(old);
        std::fs::write(&file, document.to_string()).unwrap();

        let node = start(&dir);
        assert!(node.due_activations().is_empty());
        let kept: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(
            kept["receivers"].as_object().unwrap().is_empty(),
            "and the file forgets it"
        );
    }

    #[test]
    fn a_route_on_air_for_weeks_is_not_mistaken_for_a_stale_one() {
        // `seen` is refreshed while the resource is on the node, so a
        // month-long run still restores the day the host restarts.
        let mut memory = Memory::open(None, 1_000);
        let mut state = crate::connection::idle("10.0.0.100");
        state.master_enable = true;
        memory.receiver_activated("k", &state, 1_000);
        let month = 1_000 + 30 * 24 * 60 * 60;
        memory.tend(month, |key| key == "k", |_| false);
        assert!(memory.receiver("k").is_some());
        memory.tend(
            month + FORGET_AFTER.as_secs() + REFRESH_EVERY.as_secs(),
            |_| false,
            |_| false,
        );
        assert!(
            memory.receiver("k").is_none(),
            "gone a week after it stopped being seen"
        );
    }

    #[test]
    fn an_unreadable_file_is_a_warning_not_a_failure() {
        let dir = scratch("garbage");
        std::fs::write(path_beside(&dir.join(STATE_FILE_NAME)), "{ not json").unwrap();
        let node = start(&dir);
        assert!(node.due_activations().is_empty());
        assert!(node
            .identity_warnings()
            .iter()
            .any(|warning| warning.contains("not readable JSON")));
        // And it is rewritten, working, by the next route.
        route(&node, true);
        drop(node);
        assert!(start(&dir).due_activations()[0].receiving);
    }

    #[test]
    fn a_node_that_writes_nothing_down_restores_nothing() {
        let node = Node::new(NodeConfig::default(), Identity::in_memory());
        node.register_receiver(&receiver()).unwrap();
        assert!(node.due_activations().is_empty());
    }
}
