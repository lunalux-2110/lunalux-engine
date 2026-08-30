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

    #[test]
    fn in_memory_identity_writes_nothing_and_warns_about_nothing() {
        let mut identity = Identity::in_memory();
        identity.id_for("node");
        assert!(identity.path().is_none());
        assert!(identity.warnings().is_empty());
    }
}
