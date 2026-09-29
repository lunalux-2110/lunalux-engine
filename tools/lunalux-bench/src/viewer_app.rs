//! LunaLux Viewer, from the engine's side (V-06).
//!
//! Until V-06 this process owned the machine's viewer windows: it
//! advertised every name in `[viewer] slots` as a receiver whether or not a
//! window existed, and opened windows for routes. On the bench day of
//! 2026-09-27 a controller showed three patchable viewer windows when the
//! owner had opened one. Viewer is now an application of its own, like
//! Multiview: it creates, names and keeps its windows, and each window that
//! exists registers its own receiver through the node service. The engine
//! advertises no viewer receivers of its own any more.
//!
//! What is left here is small:
//!
//! - **Where Viewer's page is**, for the link on this page.
//! - **The one-time move of the old slots into Viewer's windows**, so a
//!   machine upgrading keeps the names its operator chose, the UUIDs
//!   controllers saved routes against, and those routes.
//!
//! # The move, once
//!
//! Viewer keeps its windows in `viewer.json` beside `config.toml`. When
//! that file does not exist yet and the settings name slots of their own,
//! this writes it — one window per slot, in slot order, ids `1..N`, only
//! the first open — and re-keys each slot's NMOS identity
//! `viewer:<name>` → `lunalux-viewer:window/<id>`, route memory included
//! ([`Identity::migrate_keys`]). It runs before the node reads its
//! identity, on every start, and does nothing on every start but one:
//!
//! - an existing `viewer.json` is never touched;
//! - a machine whose identity file holds none of its slots' keys has
//!   nothing to carry, which is also what a finished move leaves behind
//!   (the keys moved), so deleting `viewer.json` later does not bring the
//!   old slots back;
//! - the compiled-in default list (`Viewer 1, Viewer 2`) counts as unset.
//!   The settings file always writes `[viewer] slots`, so a default list
//!   in it cannot be told apart from one nobody chose — and moving it
//!   would put a window on the network nobody opened, the very thing V-06
//!   exists to stop.

use std::path::{Path, PathBuf};

use lunalux_config::{Config, DEFAULT_VIEWER_SLOTS};
use lunalux_nmos_node::Identity;
use serde_json::{json, Value};

/// Viewer's saved windows, beside the settings file.
pub const STATE_FILE: &str = "viewer.json";

/// Where Viewer serves its page when its file does not say otherwise —
/// `lunalux-viewer-dev`'s `saved::DEFAULT_PAGE_PORT`, between this
/// engine's page and NMOS API (7810, 7811) and the walls' (7820 on).
/// Viewer writes the port it really got into its file when this one was
/// taken.
pub const DEFAULT_PAGE_PORT: u16 = 7815;

/// The node-service namespace Viewer's windows register under — the app
/// name it attaches as (`lunalux-viewer`), which the service keeps as is.
const NAMESPACE: &str = "lunalux-viewer";

/// What a V-05 slot's receiver was keyed under on the node.
const SLOT_PREFIX: &str = "viewer:";

/// `viewer.json` for the settings file at `config_path` — so
/// `$LUNALUX_CONFIG` moves it too.
pub fn state_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name(STATE_FILE)
}

/// Viewer's settings page: the port its file names, or
/// [`DEFAULT_PAGE_PORT`].
pub fn page_url(config_path: &Path) -> String {
    format!("http://127.0.0.1:{}/", page_port(config_path))
}

/// The port [`page_url`] names.
pub fn page_port(config_path: &Path) -> u16 {
    std::fs::read_to_string(state_path(config_path))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|state| state.get("page_port")?.as_u64())
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .unwrap_or(DEFAULT_PAGE_PORT)
}

/// The node key of Viewer window `id`'s picture receiver.
pub fn window_key(id: &str) -> String {
    format!("{NAMESPACE}:window/{id}")
}

/// The slots this machine's operator named, or nothing when the list is
/// the compiled-in default (see the module docs).
fn named_slots(config: &Config) -> Vec<String> {
    let slots = config.viewer_slots();
    if slots.iter().map(String::as_str).eq(DEFAULT_VIEWER_SLOTS) {
        return Vec::new();
    }
    slots
}

/// Moves the operator's slots into Viewer's windows, once — see the module
/// docs. Returns the names moved (empty when there was nothing to do), or
/// why `viewer.json` could not be written, in which case the identity is
/// left alone and the next start tries again.
pub fn migrate_slots(
    config: &Config,
    config_path: &Path,
    identity: &mut Identity,
) -> Result<Vec<String>, String> {
    let path = state_path(config_path);
    if path.exists() {
        return Ok(Vec::new());
    }
    let slots = named_slots(config);
    let identity_key = |name: &str| format!("receiver:{SLOT_PREFIX}{name}");
    if !slots
        .iter()
        .any(|name| identity.peek(&identity_key(name)).is_some())
    {
        return Ok(Vec::new());
    }

    let windows: Vec<Value> = slots
        .iter()
        .enumerate()
        .map(|(index, name)| {
            json!({
                "id": (index + 1).to_string(),
                "name": name,
                // The owner opened one window; the rest are listed on
                // Viewer's page, closed and off the network until opened.
                "open": index == 0,
                "from_slot": name,
            })
        })
        .collect();
    let state = json!({
        "schema": 1,
        "next_id": slots.len() + 1,
        "windows": windows,
    });
    let text = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())? + "\n";
    // Beside it first, then renamed into place: a crash mid-write must not
    // leave Viewer half a file.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, &path))
        .map_err(|e| format!("{} could not be written ({e})", path.display()))?;

    let moves: Vec<(String, String)> = slots
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                identity_key(name),
                format!("receiver:{}", window_key(&(index + 1).to_string())),
            )
        })
        .collect();
    identity.migrate_keys(&moves);
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_node::STATE_FILE_NAME;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-viewer-app-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn slots(names: &[&str]) -> Config {
        let mut config = Config::default();
        config.viewer.slots = names.iter().map(|n| n.to_string()).collect();
        config
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The contract Viewer reads, field for field.
    #[test]
    fn named_slots_become_viewer_windows_with_their_ids_and_routes() {
        let dir = scratch("moved");
        let config_path = dir.join("config.toml");
        let identity_path = dir.join(STATE_FILE_NAME);
        let (pikachu, squirtle) = {
            let mut identity = Identity::open(&identity_path);
            (
                identity.id_for("receiver:viewer:Pikachu"),
                identity.id_for("receiver:viewer:Squirtle"),
            )
        };
        // What a controller had on air, filed under the slot's node key.
        let seen = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let memory_path = dir.join("nmos-node-state.active.json");
        std::fs::write(
            &memory_path,
            json!({
                "receivers": { "viewer:Pikachu": {
                    "seen": seen,
                    "activation": { "master_enable": true },
                }},
                "senders": {},
            })
            .to_string(),
        )
        .unwrap();

        let mut identity = Identity::open(&identity_path);
        let moved = migrate_slots(
            &slots(&["Pikachu", "Squirtle"]),
            &config_path,
            &mut identity,
        )
        .unwrap();
        assert_eq!(moved, ["Pikachu", "Squirtle"]);

        assert_eq!(
            read(&dir.join("viewer.json")),
            json!({
                "schema": 1,
                "next_id": 3,
                "windows": [
                    { "id": "1", "name": "Pikachu", "open": true, "from_slot": "Pikachu" },
                    { "id": "2", "name": "Squirtle", "open": false, "from_slot": "Squirtle" },
                ],
            })
        );
        let reopened = Identity::open(&identity_path);
        assert_eq!(
            reopened.peek("receiver:lunalux-viewer:window/1"),
            Some(pikachu)
        );
        assert_eq!(
            reopened.peek("receiver:lunalux-viewer:window/2"),
            Some(squirtle)
        );
        assert_eq!(reopened.peek("receiver:viewer:Pikachu"), None);
        let memory = read(&memory_path);
        assert!(
            memory["receivers"]["lunalux-viewer:window/1"].is_object(),
            "{memory}"
        );
        assert!(memory["receivers"]["viewer:Pikachu"].is_null(), "{memory}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Every start after the first — and a `viewer.json` Viewer has since
    /// changed — is left exactly as it is.
    #[test]
    fn the_move_happens_once_and_never_overwrites_viewers_file() {
        let dir = scratch("once");
        let config_path = dir.join("config.toml");
        let identity_path = dir.join(STATE_FILE_NAME);
        Identity::open(&identity_path).id_for("receiver:viewer:Left");
        let config = slots(&["Left", "Right"]);

        let mut identity = Identity::open(&identity_path);
        assert_eq!(
            migrate_slots(&config, &config_path, &mut identity).unwrap(),
            ["Left", "Right"]
        );
        let viewers_own = "{\"schema\":1,\"next_id\":9,\"windows\":[]}";
        std::fs::write(dir.join("viewer.json"), viewers_own).unwrap();

        let mut identity = Identity::open(&identity_path);
        assert!(migrate_slots(&config, &config_path, &mut identity)
            .unwrap()
            .is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("viewer.json")).unwrap(),
            viewers_own
        );

        // Viewer's file deleted: the slots' keys have moved, so nothing
        // brings the old slots back.
        std::fs::remove_file(dir.join("viewer.json")).unwrap();
        let mut identity = Identity::open(&identity_path);
        assert!(migrate_slots(&config, &config_path, &mut identity)
            .unwrap()
            .is_empty());
        assert!(!dir.join("viewer.json").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    /// The default list is what every settings file says when nobody chose
    /// anything, so it is not moved: a window nobody opened must not
    /// appear on the network.
    #[test]
    fn the_default_slots_and_no_slots_move_nothing() {
        let dir = scratch("defaults");
        let config_path = dir.join("config.toml");
        let identity_path = dir.join(STATE_FILE_NAME);
        {
            let mut identity = Identity::open(&identity_path);
            identity.id_for("receiver:viewer:Viewer 1");
            identity.id_for("receiver:viewer:Viewer 2");
        }
        for config in [Config::default(), slots(&[])] {
            let mut identity = Identity::open(&identity_path);
            assert!(migrate_slots(&config, &config_path, &mut identity)
                .unwrap()
                .is_empty());
            assert!(!dir.join("viewer.json").exists());
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Slots this machine never advertised — no identity for any of them —
    /// have no windows to carry and no routes to keep.
    #[test]
    fn slots_the_node_never_advertised_move_nothing() {
        let dir = scratch("never");
        let mut identity = Identity::open(dir.join(STATE_FILE_NAME));
        assert!(migrate_slots(
            &slots(&["Program"]),
            &dir.join("config.toml"),
            &mut identity
        )
        .unwrap()
        .is_empty());
        assert!(!dir.join("viewer.json").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn viewers_page_is_where_its_file_says_or_7815() {
        let dir = scratch("page");
        let config_path = dir.join("config.toml");
        assert_eq!(page_url(&config_path), "http://127.0.0.1:7815/");
        std::fs::write(dir.join("viewer.json"), "{\"schema\":1,\"page_port\":7900}").unwrap();
        assert_eq!(page_url(&config_path), "http://127.0.0.1:7900/");
        std::fs::write(dir.join("viewer.json"), "not json").unwrap();
        assert_eq!(page_url(&config_path), "http://127.0.0.1:7815/");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_window_key_is_the_node_services_spelling() {
        assert_eq!(window_key("1"), "lunalux-viewer:window/1");
    }
}
