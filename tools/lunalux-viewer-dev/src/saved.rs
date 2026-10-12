//! What LunaLux Viewer keeps between runs (V-06): its windows, each with a
//! name and a place on the desk, and which of them is playing sound.
//!
//! ```text
//!   ~/Library/Application Support/LunaLux/config.toml    the machine's settings
//!   ~/Library/Application Support/LunaLux/viewer.json    Viewer's windows
//! ```
//!
//! **One file beside the machine's settings**, as the walls are (MV-10's
//! decision 1): `configuration.md` is STABLE and its TOML has no arrays,
//! and Bench rewrites `config.toml` whole. JSON because the file *is* the
//! API's shape — `GET /api/v1/viewer` answers what is written here, plus
//! what each window is doing now. `$LUNALUX_CONFIG` moves it with the
//! settings file.
//!
//! Schema 1, every field but `id` and `name` optional (a missing one is its
//! default), which is what lets LunaLux's own one-time migration of its old
//! viewer slots (V-06, `lunalux-bench`'s `node.rs`) write just
//! `{"schema":1,"next_id":N,"windows":[{"id","name","open","from_slot"}]}`:
//!
//! ```json
//! {
//!   "schema": 1,
//!   "next_id": 3,
//!   "page_port": 7815,
//!   "open_at_login": false,
//!   "sound": "1",
//!   "windows": [
//!     { "id": "1", "name": "Program", "open": true,
//!       "x": 80, "y": 60, "width": 960, "height": 540,
//!       "fullscreen": false, "labels": true, "stats": false,
//!       "open_on_route": false, "pair": 0, "sdp": null }
//!   ]
//! }
//! ```
//!
//! # A window's id is its identity
//!
//! The id is the window's NMOS key (`window/<id>`), so it is its UUID and
//! the key the node remembers its route under. A rename changes `name` and
//! nothing else, which is why a rename keeps the window routed (the owner,
//! 2026-09-27: *"they are trying to rename the patched instance of the
//! window, not making a statement about its routing"*). Ids are never
//! reused — `next_id` only grows — so a new window never inherits a
//! removed one's identity.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// The file, beside the machine's settings file.
pub const FILE_NAME: &str = "viewer.json";

/// This file's shape.
pub const SCHEMA: u64 = 1;

/// Where Viewer's settings page is served when nothing says otherwise:
/// between LunaLux's own page and NMOS API (7810, 7811) and the walls'
/// pages (7820 and up). When it is taken, Viewer serves on the next free
/// port and writes that one down here, so LunaLux's "Viewer settings"
/// link finds it.
pub const DEFAULT_PAGE_PORT: u16 = 7815;

/// The longest name a window may have — a UMD's worth, and a label a
/// controller's list can show.
const NAME_MAX: usize = 64;

/// One window.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSettings {
    pub id: String,
    pub name: String,
    /// Open on the desk. A window the operator closed stays one of
    /// Viewer's, off the network, until it is opened again.
    pub open: bool,
    /// The viewer slot this window was made from, once (V-06's migration).
    pub from_slot: Option<String>,
    /// Where it was left, in logical points, and how big.
    pub position: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
    pub fullscreen: bool,
    /// The UMD under the picture.
    pub labels: bool,
    /// The debug block over it (MV-10's, the same for a window).
    pub stats: bool,
    /// Stay on the network while closed, and open when something is
    /// routed here (the controller's convenience; off unless asked).
    pub open_on_route: bool,
    /// Which pair of the sound's channels plays: 0 is 1–2.
    pub pair: u32,
    /// A description the operator gave this window by hand — the manual
    /// path, permanent and first-class — shown whenever nothing is routed
    /// here.
    pub sdp: Option<String>,
}

impl WindowSettings {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            open: true,
            from_slot: None,
            position: None,
            size: None,
            fullscreen: false,
            labels: true,
            stats: false,
            open_on_route: false,
            pair: 0,
            sdp: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "name": self.name,
            "open": self.open,
            "fullscreen": self.fullscreen,
            "labels": self.labels,
            "stats": self.stats,
            "open_on_route": self.open_on_route,
            "pair": self.pair,
            "sdp": self.sdp,
        });
        if let Some(slot) = &self.from_slot {
            value["from_slot"] = json!(slot);
        }
        if let Some((x, y)) = self.position {
            value["x"] = json!(x);
            value["y"] = json!(y);
        }
        if let Some((width, height)) = self.size {
            value["width"] = json!(width);
            value["height"] = json!(height);
        }
        value
    }

    fn from_json(value: &Value) -> Result<Self, String> {
        let id = match value.get("id") {
            Some(Value::String(id)) if valid_id(id) => id.clone(),
            Some(Value::Number(n)) if n.as_u64().is_some_and(|n| n > 0) => n.to_string(),
            _ => return Err("a window with no id (a whole number from 1)".to_string()),
        };
        let name = name(value.get("name").unwrap_or(&Value::Null))
            .map_err(|e| format!("window {id}: {e}"))?;
        let mut window = Self::new(&id, &name);
        let flag = |field: &str, default: bool| {
            value.get(field).and_then(Value::as_bool).unwrap_or(default)
        };
        window.open = flag("open", true);
        window.fullscreen = flag("fullscreen", false);
        window.labels = flag("labels", true);
        window.stats = flag("stats", false);
        window.open_on_route = flag("open_on_route", false);
        window.pair = value
            .get("pair")
            .and_then(Value::as_u64)
            .map_or(0, |pair| pair.min(31) as u32);
        window.from_slot = value
            .get("from_slot")
            .and_then(Value::as_str)
            .map(str::to_string);
        window.sdp = value
            .get("sdp")
            .and_then(Value::as_str)
            .filter(|sdp| !sdp.trim().is_empty())
            .map(str::to_string);
        let number = |field: &str| value.get(field).and_then(Value::as_i64);
        if let (Some(x), Some(y)) = (number("x"), number("y")) {
            window.position = Some((clamp_i32(x), clamp_i32(y)));
        }
        if let (Some(w), Some(h)) = (number("width"), number("height")) {
            if w > 0 && h > 0 {
                window.size = Some((clamp_i32(w).max(160) as u32, clamp_i32(h).max(90) as u32));
            }
        }
        Ok(window)
    }
}

fn clamp_i32(n: i64) -> i32 {
    n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn valid_id(id: &str) -> bool {
    id.parse::<u64>().is_ok_and(|n| n > 0) && !id.starts_with('0')
}

/// Every window, and what belongs to Viewer rather than to one of them.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerSettings {
    /// The id the next window made is given.
    pub next_id: u64,
    pub page_port: u16,
    pub open_at_login: bool,
    /// The window whose sound is on this machine's output. One at a time:
    /// a machine has one pair of speakers.
    pub sound: Option<String>,
    /// In the order they were made.
    pub windows: Vec<WindowSettings>,
}

impl Default for ViewerSettings {
    fn default() -> Self {
        Self {
            next_id: 1,
            page_port: DEFAULT_PAGE_PORT,
            open_at_login: false,
            sound: None,
            windows: Vec::new(),
        }
    }
}

impl ViewerSettings {
    pub fn to_json(&self) -> Value {
        json!({
            "schema": SCHEMA,
            "next_id": self.next_id,
            "page_port": self.page_port,
            "open_at_login": self.open_at_login,
            "sound": self.sound,
            "windows": self.windows.iter().map(WindowSettings::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let schema = value
            .get("schema")
            .and_then(Value::as_u64)
            .unwrap_or(SCHEMA);
        if schema > SCHEMA {
            return Err(format!(
                "it was written by a newer LunaLux (schema {schema}; this one reads {SCHEMA})"
            ));
        }
        let mut settings = Self::default();
        let mut windows: Vec<WindowSettings> = Vec::new();
        for window in value
            .get("windows")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let window = WindowSettings::from_json(window)?;
            if windows.iter().any(|w| w.id == window.id) {
                return Err(format!("two windows share the id {}", window.id));
            }
            windows.push(window);
        }
        let highest = windows
            .iter()
            .filter_map(|w| w.id.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        settings.next_id = value
            .get("next_id")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(highest + 1);
        settings.page_port = value
            .get("page_port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .unwrap_or(DEFAULT_PAGE_PORT);
        settings.open_at_login = value
            .get("open_at_login")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        settings.sound = value
            .get("sound")
            .and_then(|sound| match sound {
                Value::String(id) => Some(id.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|id| windows.iter().any(|w| &w.id == id));
        settings.windows = windows;
        settings.name_slots_like_windows();
        Ok(settings)
    }

    /// One naming scheme for every window (N-28): a window carried over
    /// from an old viewer slot whose name was only a place in the list —
    /// `SLOT 1`, `Slot 2` — is called what Viewer calls a new window,
    /// `Viewer 1`, rather than one word on one machine and another on the
    /// next. Its id, so its route, is untouched; a slot the operator named
    /// (`Raichu`) keeps its name.
    fn name_slots_like_windows(&mut self) {
        for index in 0..self.windows.len() {
            let window = &self.windows[index];
            let Some(number) = placeholder_slot(&window.name) else {
                continue;
            };
            if window.from_slot.as_deref() != Some(window.name.as_str()) {
                continue;
            }
            let id = window.id.clone();
            let wanted = format!("Viewer {number}");
            let name = if self.name_free(&wanted, Some(&id)) {
                wanted
            } else {
                self.next_name()
            };
            self.windows[index].name = name;
        }
    }

    pub fn window(&self, id: &str) -> Option<&WindowSettings> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn window_mut(&mut self, id: &str) -> Option<&mut WindowSettings> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    /// Whether `name` is free for window `id` (or for a new one, `None`).
    /// Names are compared ignoring case: two windows a controller lists as
    /// `viewer.Program` and `viewer.program` are one mistake.
    pub fn name_free(&self, name: &str, id: Option<&str>) -> bool {
        !self
            .windows
            .iter()
            .any(|w| Some(w.id.as_str()) != id && w.name.eq_ignore_ascii_case(name))
    }

    /// The next `Viewer N` no window is called.
    pub fn next_name(&self) -> String {
        (1..)
            .map(|n| format!("Viewer {n}"))
            .find(|name| self.name_free(name, None))
            .expect("an unbounded range has a free name")
    }

    /// A new window called `name`, open, with the next id. Refused, in a
    /// sentence, for a name that is empty, too long or taken.
    pub fn create(&mut self, name: &str) -> Result<&WindowSettings, String> {
        let name = checked_name(name)?;
        if !self.name_free(&name, None) {
            return Err(format!("There is already a window called {name}."));
        }
        let id = self.next_id.to_string();
        self.next_id += 1;
        self.windows.push(WindowSettings::new(&id, &name));
        Ok(self.windows.last().expect("just pushed"))
    }

    /// Rename window `id`. Its id — its NMOS identity and its route — is
    /// untouched.
    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = checked_name(name)?;
        if !self.name_free(&name, Some(id)) {
            return Err(format!("There is already a window called {name}."));
        }
        let window = self
            .window_mut(id)
            .ok_or_else(|| format!("There is no window {id}."))?;
        window.name = name;
        Ok(())
    }

    /// Forget window `id` for good.
    pub fn remove(&mut self, id: &str) -> Option<WindowSettings> {
        let index = self.windows.iter().position(|w| w.id == id)?;
        if self.sound.as_deref() == Some(id) {
            self.sound = None;
        }
        Some(self.windows.remove(index))
    }
}

/// A name as typed, trimmed, or why it cannot be one.
pub fn checked_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("A window needs a name.".to_string());
    }
    if name.chars().count() > NAME_MAX {
        return Err(format!("Names are {NAME_MAX} characters at most."));
    }
    if name.chars().any(char::is_control) {
        return Err("A name is one line of text.".to_string());
    }
    Ok(name.to_string())
}

fn name(value: &Value) -> Result<String, String> {
    match value {
        Value::String(text) => checked_name(text),
        _ => Err("a window with no name".to_string()),
    }
}

/// Where Viewer's settings live, and the lock that says one Viewer has
/// them.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// Viewer's settings for the machine whose settings file is `config`.
    pub fn beside(config: &Path) -> Self {
        Self {
            path: config.with_file_name(FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What is saved, or `None` when nothing is yet.
    pub fn load(&self) -> Result<Option<ViewerSettings>, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {}: {e}", self.path.display())),
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} is not Viewer's settings: {e}", self.path.display()))?;
        ViewerSettings::from_json(&value)
            .map(Some)
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Write the settings down — beside, then renamed over, so a Viewer
    /// quit mid-save leaves the old settings or the new, never half.
    pub fn save(&self, settings: &ViewerSettings) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        }
        let staging = self
            .path
            .with_file_name(format!(".{FILE_NAME}.{}", std::process::id()));
        let text = serde_json::to_string_pretty(&settings.to_json())
            .map_err(|e| format!("writing Viewer's settings: {e}"))?;
        std::fs::write(&staging, text + "\n")
            .map_err(|e| format!("writing {}: {e}", staging.display()))?;
        std::fs::rename(&staging, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&staging);
            format!("saving {}: {e}", self.path.display())
        })
    }

    /// Claim Viewer for this process: `None` if another Viewer is running.
    /// Released by the kernel however the process ends.
    pub fn claim(&self) -> Result<Option<Lock>, String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        }
        let path = self.path.with_file_name(format!(".{FILE_NAME}.lock"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        use std::os::fd::AsRawFd;
        // SAFETY: `flock` on a descriptor this function owns; no memory is
        // passed across.
        let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        Ok(taken.then_some(Lock { _file: file }))
    }
}

/// Viewer, claimed by this process.
pub struct Lock {
    _file: std::fs::File,
}

/// A copy of `settings` with `patch`'s fields applied — the shape
/// `PATCH /api/v1/viewer` takes — or why it cannot be. Never half-applied.
pub fn apply_viewer(settings: &ViewerSettings, patch: &Value) -> Result<ViewerSettings, String> {
    let Some(fields) = patch.as_object() else {
        return Err("A change is a JSON object.".to_string());
    };
    let mut next = settings.clone();
    for (field, value) in fields {
        match field.as_str() {
            "open_at_login" => next.open_at_login = boolean(value, field)?,
            "sound" => {
                next.sound = match value {
                    Value::Null => None,
                    Value::String(id) if next.window(id).is_some() => Some(id.clone()),
                    _ => return Err(format!("There is no window {value} to play sound.")),
                }
            }
            "page_port" => {
                next.page_port = value
                    .as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .filter(|port| *port > 0)
                    .ok_or("page_port is a port number.")?
            }
            other => return Err(format!("Viewer has no setting called {other}.")),
        }
    }
    Ok(next)
}

/// A copy of window `id` with `patch`'s fields applied — the shape
/// `PATCH /api/v1/viewer/windows/<id>` takes — or why it cannot be. A
/// rename is checked against every other window's name.
pub fn apply_window(
    settings: &ViewerSettings,
    id: &str,
    patch: &Value,
) -> Result<WindowSettings, String> {
    let Some(fields) = patch.as_object() else {
        return Err("A change is a JSON object.".to_string());
    };
    let mut next = settings
        .window(id)
        .cloned()
        .ok_or_else(|| format!("There is no window {id}."))?;
    for (field, value) in fields {
        match field.as_str() {
            "name" => {
                let name = self::name(value)?;
                if !settings.name_free(&name, Some(id)) {
                    return Err(format!("There is already a window called {name}."));
                }
                next.name = name;
            }
            "open" => next.open = boolean(value, field)?,
            "fullscreen" => next.fullscreen = boolean(value, field)?,
            "labels" => next.labels = boolean(value, field)?,
            "stats" => next.stats = boolean(value, field)?,
            "open_on_route" => next.open_on_route = boolean(value, field)?,
            "pair" => {
                next.pair = value
                    .as_u64()
                    .filter(|pair| *pair < 32)
                    .ok_or("pair is 0 for channels 1–2, 1 for 3–4, and so on.")?
                    as u32
            }
            "sdp" => {
                next.sdp = match value {
                    Value::Null => None,
                    Value::String(text) if text.trim().is_empty() => None,
                    Value::String(text) => {
                        lunalux_sdp::parse(text)
                            .map_err(|e| format!("That is not a stream description: {e}"))?;
                        Some(text.clone())
                    }
                    _ => return Err("sdp is a stream description, or null.".to_string()),
                }
            }
            // What the page reads back and sends again unchanged.
            "id" | "from_slot" | "x" | "y" | "width" | "height" | "state" => {}
            other => return Err(format!("A window has no setting called {other}.")),
        }
    }
    Ok(next)
}

fn boolean(value: &Value, field: &str) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| format!("{field} is true or false."))
}

/// A settings object's fields, for a test to look at.
/// The number in a name that is only a place in a list — `SLOT 1`,
/// `slot 12`, `Slot3` — and `None` for a name somebody chose.
fn placeholder_slot(name: &str) -> Option<u32> {
    let name = name.trim();
    name.get(..4)
        .filter(|word| word.eq_ignore_ascii_case("slot"))?;
    name[4..].trim_start().parse().ok()
}

#[cfg(test)]
fn fields(value: &Value) -> &serde_json::Map<String, Value> {
    value.as_object().expect("an object")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-v06-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        Store::beside(&dir.join("config.toml"))
    }

    /// What LunaLux's migration of its old viewer slots writes (V-06) is
    /// enough: every other field takes its default.
    #[test]
    fn the_migrations_few_fields_are_a_whole_viewer() {
        let written = json!({
            "schema": 1, "next_id": 3,
            "windows": [
                {"id": "1", "name": "Pikachu", "open": true, "from_slot": "Pikachu"},
                {"id": "2", "name": "Squirtle", "open": false, "from_slot": "Squirtle"}
            ]
        });
        let settings = ViewerSettings::from_json(&written).expect("reads");
        assert_eq!(settings.next_id, 3);
        assert_eq!(settings.page_port, DEFAULT_PAGE_PORT);
        assert_eq!(settings.windows.len(), 2);
        let first = &settings.windows[0];
        assert_eq!((first.name.as_str(), first.open), ("Pikachu", true));
        assert_eq!(first.from_slot.as_deref(), Some("Pikachu"));
        assert!(first.labels && !first.stats && !first.open_on_route);
        assert!(!settings.windows[1].open);
    }

    /// N-28: "why is the viewer on lab brat I opened called viewer 1 if
    /// opening a new one is called SLOT 1". A slot carried over under a
    /// placeholder name is called the way every new window is; a slot the
    /// operator named keeps its name, and a window the operator called
    /// "Slot 4" themselves is theirs.
    #[test]
    fn a_slot_called_by_its_place_becomes_a_viewer_like_any_other() {
        let written = json!({
            "schema": 1, "next_id": 5,
            "windows": [
                {"id": "1", "name": "SLOT 1", "open": true, "from_slot": "SLOT 1"},
                {"id": "2", "name": "Raichu", "from_slot": "Raichu"},
                {"id": "3", "name": "Viewer 3"},
                {"id": "4", "name": "slot 3", "from_slot": "slot 3"},
                {"id": "5", "name": "Slot 4"}
            ]
        });
        let settings = ViewerSettings::from_json(&written).expect("reads");
        let names: Vec<&str> = settings.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            ["Viewer 1", "Raichu", "Viewer 3", "Viewer 2", "Slot 4"]
        );
        assert_eq!(
            settings.windows[0].id, "1",
            "the same window, so the same route"
        );
        assert_eq!(placeholder_slot("SLOT 12"), Some(12));
        assert_eq!(placeholder_slot("Slot3"), Some(3));
        assert_eq!(placeholder_slot("Slotted"), None);
        assert_eq!(placeholder_slot("Pichu"), None);
    }

    #[test]
    fn what_is_saved_is_what_is_read_back() {
        let store = scratch("round-trip");
        let mut settings = ViewerSettings::default();
        settings.create("Program").expect("a name");
        settings.create("Preview").expect("a name");
        let window = settings.window_mut("2").expect("made");
        window.position = Some((-1200, 40));
        window.size = Some((1280, 720));
        window.sdp = Some("v=0\r\n".into());
        settings.sound = Some("2".into());
        store.save(&settings).expect("saved");
        assert_eq!(store.load().expect("read"), Some(settings));
    }

    /// Ids are identity, so they are never handed out twice — not even
    /// after the window that had one is removed.
    #[test]
    fn a_removed_windows_id_is_never_given_to_another() {
        let mut settings = ViewerSettings::default();
        settings.create("A").unwrap();
        settings.create("B").unwrap();
        settings.remove("2");
        assert_eq!(settings.create("C").unwrap().id, "3");
        let reread = ViewerSettings::from_json(&settings.to_json()).unwrap();
        assert_eq!(reread.next_id, 4);
    }

    #[test]
    fn a_name_is_one_windows_whatever_its_case() {
        let mut settings = ViewerSettings::default();
        settings.create("Program").unwrap();
        assert!(settings.create("program").is_err());
        assert!(settings.create("  ").is_err());
        settings.create("Preview").unwrap();
        assert!(settings.rename("2", "PROGRAM").is_err());
        settings
            .rename("1", "PROGRAM")
            .expect("its own name, recased");
        assert_eq!(settings.next_name(), "Viewer 1");
    }

    /// A rename is a name: the id — the NMOS key, the route — stays.
    #[test]
    fn renaming_a_window_keeps_its_id() {
        let mut settings = ViewerSettings::default();
        settings.create("Viewer 1").unwrap();
        let renamed = apply_window(&settings, "1", &json!({"name": "Program"})).unwrap();
        assert_eq!(renamed.id, "1");
        assert_eq!(renamed.name, "Program");
    }

    #[test]
    fn a_change_is_all_or_nothing() {
        let mut settings = ViewerSettings::default();
        settings.create("Viewer 1").unwrap();
        let refused = apply_window(&settings, "1", &json!({"stats": true, "colour": "red"}));
        assert!(refused.unwrap_err().contains("colour"));
        assert!(!settings.window("1").unwrap().stats);
        assert!(apply_window(&settings, "1", &json!({"sdp": "not an sdp"})).is_err());
        assert!(apply_viewer(&settings, &json!({"sound": "9"})).is_err());
        let fine = apply_viewer(&settings, &json!({"sound": "1"})).unwrap();
        assert_eq!(fine.sound.as_deref(), Some("1"));
        assert!(fields(&fine.to_json()).contains_key("windows"));
    }

    #[test]
    fn one_viewer_at_a_time() {
        let store = scratch("claim");
        let held = store.claim().expect("claimable").expect("free");
        assert!(store.claim().expect("claimable").is_none());
        drop(held);
        assert!(store.claim().expect("claimable").is_some());
    }

    #[test]
    fn a_file_from_a_newer_lunalux_is_refused_by_name() {
        let refused = ViewerSettings::from_json(&json!({"schema": 99, "windows": []}));
        assert!(refused.unwrap_err().contains("newer"));
    }
}
