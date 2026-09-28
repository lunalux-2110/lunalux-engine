//! Which UUID a resource keeps, across restarts.
//!
//! ADR 0018: *"Resource UUIDs are stable across restarts, persisted in a
//! state file beside the config (they are identity, not operator policy, so
//! they do not live in `config.toml`)."* This is that file.
//!
//! A caller asks for the id belonging to a **key** — a short, stable name
//! for the thing, like `node`, `device`, or `sender:demo`. The first ask
//! mints a UUID and writes it down; every ask after that, in this run or
//! any later one, gets the same answer back. Keys are the host's to choose
//! and are the whole contract: a host that renames its keys between
//! releases renames its resources, and every controller watching sees
//! resources vanish and new ones appear.
//!
//! # The file
//!
//! One `key = uuid` per line, `#` comments, written for a person to read
//! and, in a pinch, to edit or delete. It is deliberately *not* the config
//! file's format-with-tables: there are no sections here, no types but one,
//! and nothing an operator is expected to set. Deleting the file is a
//! supported act — it means "forget who this machine was", and the next
//! start mints fresh ids.
//!
//! Entries for resources that are not currently registered are kept rather
//! than pruned. That is the point: a demo sender registered again next week
//! comes back with the id it had, so a controller's routing to it survives.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::uuid::Uuid;

/// The file name this state is conventionally kept in, beside the config.
/// The host chooses the directory (library code is handed its paths, never
/// finds them — `interfaces/configuration.md`); this is here so that every
/// host spells the name the same way.
pub const STATE_FILE_NAME: &str = "nmos-node-state.txt";

/// The persisted map from resource key to UUID.
#[derive(Debug, Clone)]
pub struct Identity {
    /// Where to write. `None` for [`Identity::in_memory`], which mints ids
    /// that live and die with the process.
    path: Option<PathBuf>,
    ids: BTreeMap<String, Uuid>,
    warnings: Vec<String>,
}

impl Identity {
    /// Reads the state file at `path`, or starts empty if there is none.
    ///
    /// Never fails. A file that cannot be read, or lines that cannot be
    /// understood, become [`Identity::warnings`] and the ids that *were*
    /// readable are kept: losing one resource's identity should not cost
    /// the rest of them theirs.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut identity = Self {
            ids: BTreeMap::new(),
            warnings: Vec::new(),
            path: Some(path.clone()),
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return identity,
            Err(e) => {
                identity.warnings.push(format!(
                    "{} could not be read ({e}), so this node's resources will be given new \
                     identities and will look like different resources to anything watching.",
                    path.display()
                ));
                return identity;
            }
        };
        identity.read_text(&text, &path.display().to_string());
        identity
    }

    /// Identity that is never written down — ids last as long as the
    /// process. What tests use, and the honest answer for a host that has
    /// nowhere to persist to.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            ids: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }

    /// Everything worth saying about how this identity was loaded: an
    /// unreadable file, an unreadable line, a failed write. A host shows
    /// these, because every one of them means "ids may change under you".
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The file these ids are written to, when there is one.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The id for `key`, minting and persisting one if this is the first
    /// time the key has been asked for.
    pub fn id_for(&mut self, key: &str) -> Uuid {
        self.ids_for([key])[0]
    }

    /// [`Identity::id_for`] for several keys at once, written to the file
    /// **once** rather than once per key.
    ///
    /// Registering a sender needs three ids (the sender, its flow and its
    /// source), and it happens on the path between a pattern generator
    /// reaching the wire and the bench reporting it live. Three rewrites of
    /// the state file there is three times the file system work for one
    /// logical event, and it can leave the file briefly describing a sender
    /// whose flow is not written down yet.
    pub fn ids_for<const N: usize>(&mut self, keys: [&str; N]) -> [Uuid; N] {
        let mut minted_any = false;
        let ids = keys.map(|key| match self.ids.get(key) {
            Some(id) => *id,
            None => {
                let id = Uuid::new_v4();
                self.ids.insert(key.to_string(), id);
                minted_any = true;
                id
            }
        });
        if minted_any {
            self.save();
        }
        ids
    }

    /// Moves ids from keys a previous release wrote to the keys this one
    /// uses, so a resource that was renamed *in the code* is still the
    /// same resource to every controller watching.
    ///
    /// This is the one sanctioned way around the rule in this module's
    /// docs — "a host that renames its keys between releases renames its
    /// resources". A host that has changed its key scheme knows the
    /// mapping; nothing else does, and without a way to say it the only
    /// alternative is for every saved route on the network to break on
    /// upgrade. So the host says it once, here, and the file comes out
    /// the other side spelled the new way.
    ///
    /// Three rules, and each of them is the conservative half of a choice:
    ///
    /// - **A `from` that is not on file does nothing.** A machine that
    ///   never had the old key, or has already migrated, must come out
    ///   unchanged — this is called on every start.
    /// - **A `to` that is *already* on file wins**, and `from` is left
    ///   alone. The new key having an id means this release has already
    ///   run and minted one; overwriting it would hand a resource its
    ///   *predecessor's* identity after controllers have already seen the
    ///   new one.
    /// - **A migrated `from` is removed**, not kept. The docs above keep
    ///   unregistered keys on purpose — a resource that comes back should
    ///   come back as itself — but a migrated key is not coming back
    ///   under that spelling ever again, and leaving it would be an orphan
    ///   holding a UUID that is now in use under another name.
    ///
    /// Written **once** for the whole batch, like [`Identity::ids_for`]:
    /// a key scheme changes in families (a sender brings its source and
    /// its flow), and a file caught halfway through describes a sender
    /// whose flow has a different name.
    ///
    /// **What a controller had on air moves with the id** (V-06). The
    /// node's route memory (`<identity>.active.json`, the crate's `memory`
    /// module) files a remembered activation under the resource key — the
    /// `receiver:`/`sender:` line here without its prefix — so a resource
    /// that kept its UUID but lost its route would come back to its
    /// controller looking unrouted. For every `receiver:` or `sender:` key
    /// that moved, the entry filed under it moves too, by the same rules:
    /// nothing under the old key does nothing, and an entry already under
    /// the new key wins. Only keys whose *id* moved carry a route: a route
    /// belongs to the resource a controller saw, and one that kept its
    /// predecessor's id is the only one that is still that resource.
    ///
    /// Returns how many keys actually moved, which is what a host needs to
    /// decide whether the migration is worth mentioning to the operator.
    pub fn migrate_keys(&mut self, moves: &[(String, String)]) -> usize {
        let mut moved = Vec::new();
        for (from, to) in moves {
            if from == to || self.ids.contains_key(to.as_str()) {
                continue;
            }
            if let Some(id) = self.ids.remove(from.as_str()) {
                self.ids.insert(to.clone(), id);
                moved.push((from.clone(), to.clone()));
            }
        }
        if !moved.is_empty() {
            self.save();
            if let Some(path) = &self.path {
                crate::memory::migrate_keys(&crate::memory::path_beside(path), &moved);
            }
        }
        moved.len()
    }

    /// The id on file for `key`, without minting one if there is none.
    ///
    /// [`Identity::id_for`] answers "what is this resource's id", which is
    /// a question that always has an answer. This answers "does this file
    /// already know about this key", which is what a migration and a test
    /// both need, and which minting would destroy the meaning of.
    pub fn peek(&self, key: &str) -> Option<Uuid> {
        self.ids.get(key).copied()
    }

    /// How many identities are on file — including keys nothing is
    /// currently registered under.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn read_text(&mut self, text: &str, source: &str) {
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                self.warnings.push(format!(
                    "{source} line {}: expected `key = uuid`, found {line:?}. That resource will \
                     be given a new identity.",
                    number + 1
                ));
                continue;
            };
            let key = key.trim();
            match Uuid::parse(value) {
                Some(id) if !key.is_empty() => {
                    self.ids.insert(key.to_string(), id);
                }
                _ => self.warnings.push(format!(
                    "{source} line {}: {:?} is not a resource key and a UUID. That resource will \
                     be given a new identity.",
                    number + 1,
                    line
                )),
            }
        }
    }

    /// Writes every id out, replacing the file.
    ///
    /// A failed write is a warning rather than an error because the node
    /// can still run — it just will not be the same node next time, and
    /// that is exactly what the warning says.
    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if let Err(e) = write_atomically(&path, &self.to_text()) {
            let message = format!(
                "{} could not be written ({e}), so this node's resources will be given new \
                 identities the next time it starts and will look like different resources to \
                 anything watching.",
                path.display()
            );
            // One complaint per run: this is attempted on every mint, and a
            // read-only directory would otherwise fill the list.
            if !self.warnings.contains(&message) {
                self.warnings.push(message);
            }
        }
    }

    fn to_text(&self) -> String {
        let mut text = String::from(
            "# LunaLux NMOS node identity — which UUID each of this machine's NMOS\n\
             # resources keeps. Written by LunaLux; safe to read, and safe to delete\n\
             # if you want this machine to appear as a brand new node.\n\
             #\n\
             # Deleting or changing a line makes that resource a *different* resource\n\
             # to every controller on the network, so routing to it will need redoing.\n\n",
        );
        for (key, id) in &self.ids {
            text.push_str(&format!("{key} = {id}\n"));
        }
        text
    }
}

/// Replaces `path`'s contents without ever leaving a half-written file
/// behind: identity read back as half a UUID would be worse than identity
/// that is missing.
fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory of this test's own, so tests never share state.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-nmos-node-identity-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_same_key_gets_the_same_id_within_a_run() {
        let mut identity = Identity::in_memory();
        let first = identity.id_for("node");
        assert_eq!(identity.id_for("node"), first);
        assert_ne!(identity.id_for("device"), first);
        assert_eq!(identity.len(), 2);
    }

    #[test]
    fn ids_survive_being_written_and_read_back() {
        let path = scratch("round-trip").join(STATE_FILE_NAME);
        let _ = std::fs::remove_file(&path);

        let (node, sender) = {
            let mut identity = Identity::open(&path);
            assert!(identity.is_empty());
            (identity.id_for("node"), identity.id_for("sender:demo"))
        };

        let mut reopened = Identity::open(&path);
        assert!(reopened.warnings().is_empty(), "{:?}", reopened.warnings());
        assert_eq!(reopened.id_for("node"), node);
        assert_eq!(reopened.id_for("sender:demo"), sender);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn several_ids_are_minted_together_and_land_in_the_file_together() {
        let path = scratch("together").join(STATE_FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let mut identity = Identity::open(&path);

        let [sender, source, flow] = identity.ids_for(["sender:demo", "source:demo", "flow:demo"]);

        // The file must never describe a sender whose flow is not written
        // down yet, which is what one write per id would allow.
        let written = std::fs::read_to_string(&path).unwrap();
        for (key, id) in [
            ("sender:demo", sender),
            ("source:demo", source),
            ("flow:demo", flow),
        ] {
            assert!(written.contains(&format!("{key} = {id}")), "{written}");
        }
        // Asking again mints nothing, so it answers the same and rewrites
        // nothing.
        assert_eq!(
            identity.ids_for(["sender:demo", "source:demo", "flow:demo"]),
            [sender, source, flow]
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_key_that_is_not_registered_any_more_keeps_its_id_for_next_time() {
        let path = scratch("kept").join(STATE_FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let sender = Identity::open(&path).id_for("sender:demo");

        // A run that never asks about the demo sender must not lose it.
        Identity::open(&path).id_for("node");

        assert_eq!(Identity::open(&path).id_for("sender:demo"), sender);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn an_unreadable_line_costs_one_resource_its_identity_and_says_so() {
        let path = scratch("mangled").join(STATE_FILE_NAME);
        std::fs::write(
            &path,
            "# a comment\n\nnode = 6ba7b810-9dad-41d1-80b4-00c04fd430c8\nsender:demo = wat\n\
             nonsense line\n",
        )
        .unwrap();

        let mut identity = Identity::open(&path);
        assert_eq!(
            identity.id_for("node").to_string(),
            "6ba7b810-9dad-41d1-80b4-00c04fd430c8",
            "the readable line must survive its neighbours"
        );
        assert_eq!(identity.warnings().len(), 2, "{:?}", identity.warnings());
        assert!(identity.warnings()[0].contains("line 4"));
        assert!(identity.warnings()[1].contains("line 5"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_file_that_cannot_be_written_is_complained_about_once_not_per_resource() {
        // A path *under a file* can never be created, on either platform.
        let blocker = scratch("unwritable").join("not-a-directory");
        std::fs::write(&blocker, b"x").unwrap();
        let mut identity = Identity::open(blocker.join(STATE_FILE_NAME));
        identity.id_for("node");
        identity.id_for("device");
        identity.id_for("sender:demo");

        // Three ids were minted, so three saves were attempted; the
        // operator should hear about it once, not three times.
        let write_complaints = identity
            .warnings()
            .iter()
            .filter(|w| w.contains("could not be written"))
            .count();
        assert_eq!(write_complaints, 1, "{:?}", identity.warnings());
        // And every id is still usable — a node that cannot remember who it
        // is still has to run.
        assert_ne!(identity.id_for("node"), identity.id_for("device"));
        std::fs::remove_file(&blocker).ok();
    }

    /// A key scheme that changed in the code must not change who the
    /// resources are on the network: the ids move to the new spellings and
    /// the old spellings do not survive to hold a duplicate.
    #[test]
    fn a_renamed_key_keeps_its_id_and_leaves_no_orphan_behind() {
        let path = scratch("migrated").join(STATE_FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let (sender, flow) = {
            let mut identity = Identity::open(&path);
            (identity.id_for("sender:old"), identity.id_for("flow:old"))
        };

        let mut identity = Identity::open(&path);
        let moved = identity.migrate_keys(&[
            ("sender:old".to_string(), "sender:new".to_string()),
            ("flow:old".to_string(), "flow:new".to_string()),
        ]);
        assert_eq!(moved, 2);

        // On file, under the new names, and gone from the old ones — both
        // halves, read back from disk rather than from this instance.
        let reopened = Identity::open(&path);
        assert_eq!(reopened.peek("sender:new"), Some(sender));
        assert_eq!(reopened.peek("flow:new"), Some(flow));
        assert_eq!(reopened.peek("sender:old"), None);
        assert_eq!(reopened.peek("flow:old"), None);
        assert_eq!(reopened.len(), 2, "a migration must not double the file");
        std::fs::remove_file(&path).ok();
    }

    /// Called on every start, so the second start — and every one after —
    /// has to be a no-op that rewrites nothing and, above all, does not
    /// hand the new key its predecessor's id after controllers have seen
    /// the one it minted.
    #[test]
    fn migrating_twice_changes_nothing_and_never_overwrites_a_live_id() {
        let mut identity = Identity::in_memory();
        let old = identity.id_for("sender:old");
        assert_eq!(
            identity.migrate_keys(&[("sender:old".into(), "sender:new".into())]),
            1
        );
        let new = identity.peek("sender:new").expect("it moved");
        assert_eq!(new, old);
        // Nothing left to move.
        assert_eq!(
            identity.migrate_keys(&[("sender:old".into(), "sender:new".into())]),
            0
        );

        // And the case that matters: the old key comes *back* — a file
        // restored from a backup, say — while the new one is already in
        // use. The id controllers have seen must win.
        let resurrected = identity.id_for("sender:old");
        assert_ne!(resurrected, new);
        assert_eq!(
            identity.migrate_keys(&[("sender:old".into(), "sender:new".into())]),
            0,
            "a live id must not be overwritten by its predecessor"
        );
        assert_eq!(identity.peek("sender:new"), Some(new));
    }

    /// A migration nothing matches is the ordinary case on every machine
    /// that never ran the old release, and it must cost nothing.
    #[test]
    fn a_migration_with_nothing_to_move_leaves_the_file_alone() {
        let path = scratch("nothing-to-move").join(STATE_FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let node = Identity::open(&path).id_for("node");

        let mut identity = Identity::open(&path);
        assert_eq!(
            identity.migrate_keys(&[("sender:old".into(), "sender:new".into())]),
            0
        );
        assert_eq!(identity.peek("sender:new"), None);
        assert_eq!(Identity::open(&path).peek("node"), Some(node));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn in_memory_identity_writes_nothing_and_warns_about_nothing() {
        let mut identity = Identity::in_memory();
        identity.id_for("node");
        assert!(identity.path().is_none());
        assert!(identity.warnings().is_empty());
    }
}
