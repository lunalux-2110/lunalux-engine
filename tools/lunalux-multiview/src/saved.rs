//! A wall's saved settings: one file per wall, beside the machine's
//! `config.toml`, restored every time the wall opens (MV-10).
//!
//! # Where, and why not in `config.toml`
//!
//! ```text
//!   ~/Library/Application Support/LunaLux/config.toml     the machine
//!   ~/Library/Application Support/LunaLux/walls/1.json    Multiview 1
//!   ~/Library/Application Support/LunaLux/walls/1.lmv     its custom layout, if it has one
//!   ~/Library/Application Support/LunaLux/walls/2.json    Multiview 2
//! ```
//!
//! (`~/.config/lunalux/walls/` on Linux; `$LUNALUX_CONFIG` moves the
//! directory with the file, which is how tests get one of their own.)
//!
//! Three reasons it is a directory of documents and not a table in the
//! machine's file, each sufficient on its own:
//!
//! - **R-03's precedent**, ratified in `interfaces/configuration.md`: when
//!   the schema wants a collection of documents, store documents. A
//!   machine has any number of walls (ADR 0033 §1), and the file's format
//!   has no arrays by design.
//! - **Nobody else writes these.** LunaLux Bench rewrites `config.toml`
//!   whole from what it loaded at start, so a wall saving into it would
//!   have its settings put back by the next Settings save in Bench. One
//!   wall writes one file, and nothing else touches it.
//! - **It is instance state** (ADR 0017's second tier): which pictures are
//!   on this wall, where it sends them — the wall's, not the machine's.
//!
//! JSON rather than the machine file's TOML subset because the document
//! *is* the wall's API: `GET /api/v1/wall` serves this shape and a `PATCH`
//! takes any part of it, so the file, the page and an automation system
//! all speak one shape. A person can still open it and read it.
//!
//! # Identity
//!
//! A wall is its **id** (`1`, `2`, …), never its name: the name is the
//! operator's to change on the page, the id is what its NMOS keys are
//! built from. Wall 1 registers its tiles and outputs under exactly the
//! keys a wall used before MV-10 — so the routes a controller already had
//! to `multiview.Tile 1` still land — and every later wall under its own
//! prefix, so two walls on one machine never claim each other's tiles.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use lunalux_view::audio::Side;
use lunalux_view::chrome::WindowPlace;
use lunalux_view::labels::UmdLines;
use serde_json::{json, Map, Value};

/// The shape this build writes. A file from a later build that says a
/// higher number is still read, field by field, with what this build does
/// not know ignored.
///
/// 2 (MV-20): the wall has a `rate`, and an output's `fps` may be `"auto"`
/// — follow the rate. A schema-1 file wrote every output's fps as a number,
/// and 60 was the only default there was, so a schema-1 `60` is read as
/// `"auto"`: nobody chose it, and half rate should halve it.
pub const SCHEMA: u64 = 2;

/// The wall's rate (MV-20): the owner's "performance mode". Every tile
/// processes one frame in [`Rate::stride`] of its stream; the rest are
/// dropped before placement or decode, which is where a fanless Mac's heat
/// comes from. The network still carries every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rate {
    #[default]
    Full,
    Half,
}

impl Rate {
    /// As the file, the API and the page say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Rate::Full => "full",
            Rate::Half => "half",
        }
    }

    /// One frame kept in this many.
    pub fn stride(self) -> u32 {
        match self {
            Rate::Full => 1,
            Rate::Half => 2,
        }
    }

    /// What an output left on `"auto"` sends at: 60, or 30 at half rate.
    pub fn output_fps(self) -> u32 {
        AUTO_FPS / self.stride()
    }
}

/// An output's fps at full rate when nobody chose one — the default every
/// wall had before MV-20.
const AUTO_FPS: u32 = 60;

/// The first wall's settings page port. The machine's own ports are 7810
/// (Bench) and 7811 (its NMOS node); walls count up from here, one each,
/// so the Nth wall is on `7819 + N` unless it was told otherwise.
pub const FIRST_PAGE_PORT: u16 = 7820;

/// Where a wall opened from the command line (not a saved wall) looks for
/// a free port — clear of the saved walls' own, so a test run can never
/// take the port a saved wall will want at login.
pub const SCRATCH_PAGE_PORT: u16 = 7840;

/// Rasters the page offers. Any other is typed: RES-01 is "arbitrary
/// resolutions", and a list is a convenience rather than a limit.
pub const SIZES: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

/// The largest raster a wall is sent at. 8K is past anything the codec or
/// a 10G link carries at 60 fps; this is a typo guard, not a claim.
const MAX_EDGE: u32 = 7680;

/// One output of the wall — the compressed ST 2110-22 re-send or the
/// uncompressed ST 2110-20 one. Every field is a command-line flag of the
/// same name (`--resend-size` is `resend.size`).
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    /// Whether the wall has this output. Off means no sender, no NMOS
    /// advert and nothing composed; a controller's IS-05 stop is a
    /// different thing, and leaves this on.
    pub enabled: bool,
    /// The multicast group (or unicast address) it goes to.
    pub group: Ipv4Addr,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    /// Frames a second, or `None` to follow the wall's rate (MV-20):
    /// [`Rate::output_fps`]. A number chosen here wins over the rate.
    pub fps: Option<u32>,
    /// Which codec compresses it. Meaningless for the uncompressed output.
    pub codec: String,
    /// Target bits per pixel. Meaningless for the uncompressed output.
    pub bpp: f64,
    /// The interface it leaves by; `None` is the wall's own.
    pub interface: Option<String>,
    /// What a controller calls it, as typed on the page. Empty — the
    /// default — is `<wall name> · PGM` ([`WallSettings::resend_label`]).
    pub label: String,
    /// Whether the tiles' names are burnt into it — when the wall's own
    /// labels are on. Off is for a downstream that burns in its own.
    pub labels: bool,
    /// "Large packets (LunaLux receivers only)" (ADR 0035 decision 2): an
    /// 8000-byte payload budget instead of the standard one. Off by
    /// default, on either output — the compressed one since TR-10, when
    /// its stream began declaring its datagram size.
    pub large_packets: bool,
}

impl Output {
    /// What this output sends at, on a wall running at `rate`.
    pub fn fps_at(&self, rate: Rate) -> u32 {
        self.fps.unwrap_or_else(|| rate.output_fps())
    }
}

/// How the wall's sound is laid out on the wire (MV-11): the OBS output's
/// two shapes, by the same names on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Shape {
    /// ST 2110-30's conformance level A, which every 2110 receiver takes:
    /// two channels, 1 ms packets — the pair the operator is listening to.
    #[default]
    Standard,
    /// Sixteen channels at 125 µs, which is what a Blackmagic converter
    /// embeds into its SDI output — and the only shape it does, whatever
    /// its NMOS capabilities say (PTP-02's bench, 2026-09-21). The heard
    /// tile's channels go where they came from, silence above.
    SdiEmbed,
}

impl Shape {
    pub fn as_str(self) -> &'static str {
        match self {
            Shape::Standard => "standard",
            Shape::SdiEmbed => "sdi-embed",
        }
    }

    /// Channels on the wire.
    pub fn channels(self) -> u16 {
        match self {
            Shape::Standard => 2,
            Shape::SdiEmbed => 16,
        }
    }

    /// Nanoseconds of sound in each packet.
    pub fn ptime_ns(self) -> u64 {
        match self {
            Shape::Standard => 1_000_000,
            Shape::SdiEmbed => 125_000,
        }
    }
}

/// The wall's sound output (MV-11): the heard tile's sound, as its own
/// ST 2110-30 sender, cut from the same session as the uncompressed
/// picture so Bench's audio-follow routes the two together.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundOutput {
    pub enabled: bool,
    pub group: Ipv4Addr,
    pub port: u16,
    pub shape: Shape,
    /// The interface it leaves by; `None` is the wall's own.
    pub interface: Option<String>,
    /// What a controller calls it, as typed on the page. Empty — the
    /// default — is `<wall name> · PGM sound`.
    pub label: String,
}

pub use crate::tiles::Mix;

/// The most channels a tile's sound can put in the mix.
pub const MIX_CHANNELS: u16 = 64;

/// One tile's pair alone (MV-31): the mix a click on a tile, its number
/// key, or the menu's *Channels* makes — pair 0 being channels 1–2, left
/// and right. Knowing the sound's `channels`, a pair past its last wraps
/// round (MV-11's rule) and a lone last channel is heard in both ears; not
/// knowing them, it is the pair as asked.
pub fn pair_alone(key: &str, pair: u32, channels: Option<u16>) -> Mix {
    let mut sides = BTreeMap::new();
    match channels.filter(|&channels| channels > 0) {
        Some(channels) => {
            let pairs = u32::from(channels).div_ceil(2);
            let first = (pair % pairs * 2) as u16;
            if first + 1 < channels {
                sides.insert(first + 1, Side::Left);
                sides.insert(first + 2, Side::Right);
            } else {
                sides.insert(first + 1, Side::Both);
            }
        }
        None => {
            let first = (pair.min(u32::from(MIX_CHANNELS) / 2 - 1) * 2) as u16;
            sides.insert(first + 1, Side::Left);
            sides.insert(first + 2, Side::Right);
        }
    }
    BTreeMap::from([(key.to_string(), sides)])
}

/// Everything a wall is, as it is saved and served.
#[derive(Debug, Clone, PartialEq)]
pub struct WallSettings {
    /// `None` for a wall opened from the command line: it is not saved,
    /// and its keys are the pre-MV-10 ones.
    pub id: Option<String>,
    pub name: String,
    /// A preset (`2x2`), or a layout file — a relative path is inside the
    /// walls directory, which is where the page saves an edited one.
    pub layout: String,
    /// Tile names by key, over whatever the layout calls them.
    pub tile_names: BTreeMap<String, String>,
    /// MV-32: what a tile is, by key, over what the layout says —
    /// `"difference"` or `"picture"`. Kept when a layout without the tile
    /// is chosen, like its name, so switching back brings it back.
    pub tile_kinds: BTreeMap<String, TileKind>,
    pub labels: bool,
    /// Which of a UMD's two lines are drawn, when `labels` are on — the
    /// page's per-line switches (MV-18), `"umd": {"name", "address"}`.
    pub umd: UmdLines,
    pub stats: bool,
    /// Full, or half: every other frame of every tile (MV-20).
    pub rate: Rate,
    pub fullscreen: bool,
    pub open_at_login: bool,
    /// The interface the tiles are received on; `None` is the machine's.
    pub interface: Option<String>,
    pub page_port: u16,
    pub resend: Output,
    pub resend20: Output,
    /// MV-31: what is heard — on the speakers and on the sound output —
    /// summed to stereo. Kept when a layout without a tile is chosen, like
    /// its name, so switching back brings it back. `"sound": key` is
    /// still the way to hear one tile's pair alone (MV-11's), and `null`
    /// empties it.
    pub mix: Mix,
    /// MV-11: which pair of a tile's channels hearing it alone picks: 0 is
    /// 1–2, as Viewer's `pair` is.
    pub pair: u32,
    pub resend30: SoundOutput,
    /// V-07: where the wall's window was and how big, so it opens there
    /// again — `"window": {"x", "y", "width", "height"}`, `x` and `y`
    /// absent where the window system would not say (Wayland). `None`
    /// until the window has been somewhere: the layout's size, where the
    /// system puts new windows.
    pub window: Option<WindowPlace>,
}

impl WallSettings {
    /// A new wall's settings. `id` is a number as text; anything else is
    /// treated as wall 1, which is what a scratch wall's addresses are.
    pub fn new(id: Option<&str>) -> Self {
        let n: u16 = id.and_then(|id| id.parse().ok()).unwrap_or(1).max(1);
        // Two groups per wall, counting up, so a second wall's outputs
        // never land on the first's. The first wall's are the ones the
        // flags have always defaulted to.
        let base = (2 * (n as u32 - 1)).min(250) as u8;
        Self {
            id: id.map(str::to_string),
            name: format!("Multiview {n}"),
            layout: "2x2".to_string(),
            tile_names: BTreeMap::new(),
            tile_kinds: BTreeMap::new(),
            labels: true,
            umd: UmdLines::ALL,
            stats: false,
            rate: Rate::Full,
            fullscreen: false,
            open_at_login: false,
            interface: None,
            page_port: match id {
                Some(_) => FIRST_PAGE_PORT.saturating_add(n - 1),
                None => SCRATCH_PAGE_PORT,
            },
            resend: Output {
                enabled: false,
                group: Ipv4Addr::new(239, 20, 2, base + 1),
                port: 20000,
                width: 1920,
                height: 1080,
                fps: None,
                codec: "pyrowave".to_string(),
                bpp: 4.0,
                interface: None,
                label: String::new(),
                labels: true,
                large_packets: false,
            },
            resend20: Output {
                enabled: false,
                group: Ipv4Addr::new(239, 20, 2, base + 2),
                port: 20002,
                width: 1920,
                height: 1080,
                fps: None,
                codec: String::new(),
                bpp: 0.0,
                interface: None,
                label: String::new(),
                labels: true,
                large_packets: false,
            },
            mix: Mix::new(),
            pair: 0,
            // A group of its own per wall, clear of every wall's pictures
            // (which count up in 239.20.2.x), so wall 2's sound never lands
            // on wall 1's anything.
            resend30: SoundOutput {
                enabled: false,
                group: Ipv4Addr::new(239, 20, 3, n.min(250) as u8),
                port: 20004,
                shape: Shape::Standard,
                interface: None,
                label: String::new(),
            },
            window: None,
        }
    }

    /// What this wall's NMOS keys start with: nothing for wall 1 and a
    /// command-line wall (the keys every wall had before MV-10), `wall2/`
    /// and so on after that.
    pub fn key_prefix(&self) -> String {
        match self.id.as_deref() {
            None | Some("1") => String::new(),
            Some(id) => format!("wall{id}/"),
        }
    }

    /// What a controller's list calls this wall's tiles, before each
    /// tile's own name: the wall's name, `Multiview 1` (N-28). The node
    /// service puts the machine first, so tile 3 reads
    /// `prawnstar · Multiview 1 · Tile 3`.
    pub fn label_prefix(&self) -> String {
        self.name.clone()
    }

    /// What a controller calls the compressed output: the name typed on
    /// the page, or `<wall name> · PGM` (N-28) — the machine in front of
    /// either, put there by the node service.
    pub fn resend_label(&self) -> String {
        self.output_label(&self.resend.label, "PGM")
    }

    /// The uncompressed output's: `<wall name> · PGM raw` untyped.
    pub fn resend20_label(&self) -> String {
        self.output_label(&self.resend20.label, "PGM raw")
    }

    /// The sound output's: `<wall name> · PGM sound` untyped.
    pub fn resend30_label(&self) -> String {
        self.output_label(&self.resend30.label, "PGM sound")
    }

    fn output_label(&self, typed: &str, what: &str) -> String {
        match typed.trim() {
            "" => format!("{} · {what}", self.name),
            typed => typed.to_string(),
        }
    }

    /// Whether this wall is saved (opened as a saved wall) rather than
    /// opened from the command line.
    pub fn is_saved(&self) -> bool {
        self.id.is_some()
    }

    /// The whole document, as the file and the API have it.
    pub fn to_json(&self) -> Value {
        json!({
            "schema": SCHEMA,
            "id": self.id,
            "name": self.name,
            "layout": self.layout,
            "tile_names": self.tile_names,
            "tile_kinds": self
                .tile_kinds
                .iter()
                .map(|(key, kind)| (key.clone(), kind.as_str()))
                .collect::<BTreeMap<_, _>>(),
            "labels": self.labels,
            "umd": { "name": self.umd.name, "address": self.umd.address },
            "stats": self.stats,
            "rate": self.rate.as_str(),
            "fullscreen": self.fullscreen,
            "open_at_login": self.open_at_login,
            "interface": self.interface,
            "page_port": self.page_port,
            "resend": output_json(&self.resend, true),
            "resend20": output_json(&self.resend20, false),
            "mix": mix_json(&self.mix),
            "pair": self.pair,
            "resend30": {
                "enabled": self.resend30.enabled,
                "group": self.resend30.group.to_string(),
                "port": self.resend30.port,
                "shape": self.resend30.shape.as_str(),
                "interface": self.resend30.interface,
                "label": self.resend30.label,
            },
            "window": self.window.map(window_json),
        })
    }

    /// A wall read from its file: this build's defaults for its id, with
    /// everything the file says over them. A field this build does not
    /// know is ignored rather than refused — a file written by a newer
    /// LunaLux must still open — and a field it knows but cannot use is a
    /// sentence naming the field.
    pub fn from_json(id: &str, value: &Value) -> Result<Self, String> {
        let mut wall = Self::new(Some(id));
        wall.apply(value, Unknown::Ignore)?;
        // Before N-28 an untyped output name was written down as the
        // default it then had, `multiview.PGM`: read it as what it was —
        // nobody's choice — so it follows the machine and the wall now.
        let old = old_label_prefix(wall.id.as_deref());
        for (label, what) in [
            (&mut wall.resend.label, "PGM"),
            (&mut wall.resend20.label, "PGM raw"),
            (&mut wall.resend30.label, "PGM sound"),
        ] {
            if *label == format!("{old}.{what}") {
                label.clear();
            }
        }
        // Schema 1 wrote the only default there was as a number (see
        // [`SCHEMA`]); read it as what it was — nobody's choice.
        if value.get("schema").and_then(Value::as_u64).unwrap_or(1) < 2 {
            for output in [&mut wall.resend, &mut wall.resend20] {
                if output.fps == Some(AUTO_FPS) {
                    output.fps = None;
                }
            }
        }
        Ok(wall)
    }

    /// Change what `patch` names and nothing else — the page's and the
    /// API's one verb. Returns which top-level fields changed. Refused
    /// whole, with the first problem named, if any field is wrong: a
    /// half-applied change is worse than none.
    pub fn apply(&mut self, patch: &Value, unknown: Unknown) -> Result<Vec<String>, String> {
        let Some(patch) = patch.as_object() else {
            return Err("a change to a wall is a JSON object of the fields to change".to_string());
        };
        let before = self.clone();
        let mut next = self.clone();
        // MV-11's `sound`, read once every other field is — a `pair` in
        // the same change is the pair it means.
        let mut alone = None;
        for (key, value) in patch {
            match key.as_str() {
                // Carried by the file for a reader; not settable.
                "schema" | "id" => {}
                "name" => next.name = name(value, "name")?,
                "layout" => next.layout = text(value, "layout")?,
                "tile_names" => next.tile_names = tile_names(value)?,
                "tile_kinds" => next.tile_kinds = tile_kinds(value)?,
                "labels" => next.labels = boolean(value, "labels")?,
                "umd" => apply_umd(&mut next.umd, value, unknown)?,
                "stats" => next.stats = boolean(value, "stats")?,
                "rate" => next.rate = rate(value)?,
                "fullscreen" => next.fullscreen = boolean(value, "fullscreen")?,
                "open_at_login" => next.open_at_login = boolean(value, "open_at_login")?,
                "interface" => next.interface = optional_text(value, "interface")?,
                "page_port" => next.page_port = port(value, "page_port")?,
                "resend" => apply_output(&mut next.resend, value, "resend", unknown)?,
                "resend20" => apply_output(&mut next.resend20, value, "resend20", unknown)?,
                "sound" => alone = Some(optional_text(value, "sound")?),
                "mix" => next.mix = mix(value)?,
                "pair" => next.pair = pair(value)?,
                "resend30" => apply_sound_output(&mut next.resend30, value, unknown)?,
                "window" => next.window = window(value)?,
                other => {
                    if unknown == Unknown::Refuse {
                        return Err(format!(
                            "`{other}` is not a wall setting. The settings are: {}",
                            FIELDS.join(", ")
                        ));
                    }
                }
            }
        }
        if let Some(alone) = alone {
            next.mix = match alone {
                Some(key) => pair_alone(&key, next.pair, None),
                None => Mix::new(),
            };
        }
        if next.resend.enabled
            && next.resend20.enabled
            && (next.resend.group, next.resend.port) == (next.resend20.group, next.resend20.port)
        {
            return Err(format!(
                "Both outputs are going to {}:{}. They are two different streams — give the \
                 uncompressed one its own group or port.",
                next.resend.group, next.resend.port
            ));
        }
        for picture in [&next.resend, &next.resend20] {
            if next.resend30.enabled
                && picture.enabled
                && (picture.group, picture.port) == (next.resend30.group, next.resend30.port)
            {
                return Err(format!(
                    "The sound output and a picture output are both going to {}:{}. Give the \
                     sound its own group or port.",
                    picture.group, picture.port
                ));
            }
        }
        let changed = changed_fields(&before, &next);
        *self = next;
        Ok(changed)
    }
}

/// What [`WallSettings::apply`] does with a field it does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    /// A file from a newer build: read what is known.
    Ignore,
    /// A request: say so, because a typo that changes nothing silently is
    /// the worst answer an automation system can get.
    Refuse,
}

/// The top-level fields, in the order the page shows them.
const FIELDS: [&str; 20] = [
    "name",
    "layout",
    "tile_names",
    "tile_kinds",
    "labels",
    "umd",
    "stats",
    "rate",
    "fullscreen",
    "open_at_login",
    "interface",
    "page_port",
    "resend",
    "resend20",
    "mix",
    "sound",
    "pair",
    "resend30",
    "window",
    "schema",
];

/// What wall `id`'s names started with before N-28: `multiview`,
/// `multiview2`. Read only to recognise an output name nobody typed.
fn old_label_prefix(id: Option<&str>) -> String {
    match id {
        None | Some("1") => "multiview".to_string(),
        Some(id) => format!("multiview{id}"),
    }
}

fn output_json(output: &Output, coded: bool) -> Value {
    let mut map = Map::new();
    map.insert("enabled".into(), json!(output.enabled));
    map.insert("group".into(), json!(output.group.to_string()));
    map.insert("port".into(), json!(output.port));
    map.insert(
        "size".into(),
        json!(format!("{}x{}", output.width, output.height)),
    );
    map.insert(
        "fps".into(),
        output.fps.map_or_else(|| json!("auto"), |fps| json!(fps)),
    );
    if coded {
        map.insert("codec".into(), json!(output.codec));
        map.insert("bpp".into(), json!(output.bpp));
    }
    map.insert("interface".into(), json!(output.interface));
    map.insert("label".into(), json!(output.label));
    map.insert("labels".into(), json!(output.labels));
    map.insert("large_packets".into(), json!(output.large_packets));
    Value::Object(map)
}

fn apply_output(
    output: &mut Output,
    value: &Value,
    which: &str,
    unknown: Unknown,
) -> Result<(), String> {
    let Some(fields) = value.as_object() else {
        return Err(format!("`{which}` is an object of that output's settings"));
    };
    let coded = which == "resend";
    for (key, value) in fields {
        let field = format!("{which}.{key}");
        match key.as_str() {
            "enabled" => output.enabled = boolean(value, &field)?,
            "group" => output.group = group(value, &field)?,
            "port" => output.port = port(value, &field)?,
            "size" => (output.width, output.height) = size(value, &field)?,
            "fps" => output.fps = output_fps(value, &field)?,
            "codec" if coded => output.codec = name(value, &field)?,
            "bpp" if coded => output.bpp = bpp(value, &field)?,
            "interface" => output.interface = optional_text(value, &field)?,
            "label" => output.label = output_name(value, &field)?,
            "labels" => output.labels = boolean(value, &field)?,
            "large_packets" => output.large_packets = boolean(value, &field)?,
            other => {
                if unknown == Unknown::Refuse {
                    return Err(format!("`{which}.{other}` is not a setting of that output"));
                }
            }
        }
    }
    Ok(())
}

/// The sound output's settings (MV-11), each on its own.
fn apply_sound_output(
    output: &mut SoundOutput,
    value: &Value,
    unknown: Unknown,
) -> Result<(), String> {
    let Some(fields) = value.as_object() else {
        return Err("`resend30` is an object of the sound output's settings".to_string());
    };
    for (key, value) in fields {
        let field = format!("resend30.{key}");
        match key.as_str() {
            "enabled" => output.enabled = boolean(value, &field)?,
            "group" => output.group = group(value, &field)?,
            "port" => output.port = port(value, &field)?,
            "shape" => output.shape = shape(value)?,
            "interface" => output.interface = optional_text(value, &field)?,
            "label" => output.label = output_name(value, &field)?,
            other => {
                if unknown == Unknown::Refuse {
                    return Err(format!(
                        "`resend30.{other}` is not a setting of the sound output"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn shape(value: &Value) -> Result<Shape, String> {
    match value.as_str().map(str::trim) {
        Some("standard") => Ok(Shape::Standard),
        Some("sdi-embed") => Ok(Shape::SdiEmbed),
        _ => Err(
            "`resend30.shape` is \"standard\" (2 channels, 1 ms — any 2110 receiver) or \
             \"sdi-embed\" (16 channels, 125 µs — what a Blackmagic converter embeds)"
                .to_string(),
        ),
    }
}

/// The mix as the file has it: `{"pgm": {"1": "L", "2": "R"}}`.
pub fn mix_json(mix: &Mix) -> Value {
    Value::Object(
        mix.iter()
            .map(|(key, sides)| {
                let sides = sides
                    .iter()
                    .map(|(channel, side)| (channel.to_string(), json!(side.as_str())))
                    .collect::<Map<_, _>>();
                (key.clone(), Value::Object(sides))
            })
            .collect(),
    )
}

/// A whole mix, each tile's channels each to `L`, `R` or `LR`. A tile with
/// no channels is not in it.
fn mix(value: &Value) -> Result<Mix, String> {
    const SHAPE: &str = "`mix` is an object of tile key to an object of channel (from 1) to \
                         \"L\", \"R\" or \"LR\", e.g. {\"pgm\": {\"1\": \"L\", \"2\": \"R\"}}";
    let Some(tiles) = value.as_object() else {
        return Err(SHAPE.to_string());
    };
    let mut mix = Mix::new();
    for (key, channels) in tiles {
        let Some(channels) = channels.as_object() else {
            return Err(SHAPE.to_string());
        };
        let mut sides = BTreeMap::new();
        for (channel, side) in channels {
            let number = channel
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|n| (1..=MIX_CHANNELS).contains(n))
                .ok_or_else(|| {
                    format!("`mix.{key}.{channel}`: a channel is 1 to {MIX_CHANNELS}")
                })?;
            let side = side
                .as_str()
                .and_then(Side::parse)
                .ok_or_else(|| format!("`mix.{key}.{channel}` is \"L\", \"R\" or \"LR\""))?;
            sides.insert(number, side);
        }
        if !sides.is_empty() && !key.trim().is_empty() {
            mix.insert(key.trim().to_string(), sides);
        }
    }
    Ok(mix)
}

/// A pair of a sound's channels: 0 for 1–2, as Viewer counts them.
fn pair(value: &Value) -> Result<u32, String> {
    match value.as_u64() {
        Some(pair @ 0..=31) => Ok(pair as u32),
        _ => Err("`pair` is 0 for channels 1–2, 1 for 3–4, and so on".to_string()),
    }
}

/// A window's place as the file has it: `x` and `y` only when known.
fn window_json(place: WindowPlace) -> Value {
    let mut map = Map::new();
    if let Some((x, y)) = place.position {
        map.insert("x".into(), json!(x));
        map.insert("y".into(), json!(y));
    }
    map.insert("width".into(), json!(place.size.0));
    map.insert("height".into(), json!(place.size.1));
    Value::Object(map)
}

/// `window`: where the wall's window goes, or `null` for wherever the
/// system puts it. A size is whole points from 64 to 16384 each way; a
/// position is both of `x` and `y` or neither.
fn window(value: &Value) -> Result<Option<WindowPlace>, String> {
    const SHAPE: &str = "`window` is {\"x\", \"y\", \"width\", \"height\"} in points, or null";
    if value.is_null() {
        return Ok(None);
    }
    let fields = value.as_object().ok_or(SHAPE)?;
    let side = |key: &str| -> Result<u32, String> {
        match fields.get(key).and_then(Value::as_u64) {
            Some(n @ 64..=16384) => Ok(n as u32),
            _ => Err(format!(
                "`window.{key}` is a whole number of points, 64 to 16384"
            )),
        }
    };
    let at = |key: &str| {
        fields
            .get(key)
            .map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok()))
    };
    let position = match (at("x"), at("y")) {
        (None, None) => None,
        (Some(Some(x)), Some(Some(y))) => Some((x, y)),
        _ => return Err("`window.x` and `window.y` are whole numbers, both or neither".into()),
    };
    Ok(Some(WindowPlace {
        position,
        size: (side("width")?, side("height")?),
    }))
}

/// The UMD's line switches: either or both, the other kept.
fn apply_umd(umd: &mut UmdLines, value: &Value, unknown: Unknown) -> Result<(), String> {
    let Some(fields) = value.as_object() else {
        return Err("`umd` is an object: which of the UMD's lines are drawn".to_string());
    };
    for (key, value) in fields {
        let field = format!("umd.{key}");
        match key.as_str() {
            "name" => umd.name = boolean(value, &field)?,
            "address" => umd.address = boolean(value, &field)?,
            other => {
                if unknown == Unknown::Refuse {
                    return Err(format!(
                        "`umd.{other}` is not one of the UMD's lines. They are: name, address"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Which top-level fields differ — an output counts as one field.
fn changed_fields(a: &WallSettings, b: &WallSettings) -> Vec<String> {
    let (a, b) = (a.to_json(), b.to_json());
    FIELDS
        .iter()
        .filter(|field| a.get(**field) != b.get(**field))
        .map(|field| field.to_string())
        .collect()
}

fn boolean(value: &Value, field: &str) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| format!("`{field}` is true or false"))
}

fn text(value: &Value, field: &str) -> Result<String, String> {
    match value.as_str().map(str::trim) {
        Some(text) if !text.is_empty() => Ok(text.to_string()),
        _ => Err(format!("`{field}` needs some text")),
    }
}

/// A name: text, one line, short enough to fit where names go.
fn name(value: &Value, field: &str) -> Result<String, String> {
    let text = text(value, field)?;
    if text.contains(['\n', '\r']) {
        return Err(format!("`{field}` is one line"));
    }
    if text.chars().count() > 64 {
        return Err(format!("`{field}` is longer than 64 characters"));
    }
    Ok(text)
}

/// An output's name, or empty for its default (N-28): `null` and `""`
/// both mean "not typed".
fn output_name(value: &Value, field: &str) -> Result<String, String> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(text) if text.trim().is_empty() => Ok(String::new()),
        _ => name(value, field),
    }
}

/// Text or nothing: `null` and `""` both mean "not set".
fn optional_text(value: &Value, field: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.trim().is_empty() => Ok(None),
        Value::String(text) => Ok(Some(text.trim().to_string())),
        _ => Err(format!("`{field}` is text, or empty for the default")),
    }
}

fn tile_names(value: &Value) -> Result<BTreeMap<String, String>, String> {
    let Some(map) = value.as_object() else {
        return Err("`tile_names` is an object of tile key to name".to_string());
    };
    let mut out = BTreeMap::new();
    for (key, name_value) in map {
        let field = format!("tile_names.{key}");
        let label = name(name_value, &field)?;
        if label.contains('#') {
            return Err(format!("`{field}` cannot contain `#`"));
        }
        out.insert(key.clone(), label);
    }
    Ok(out)
}

/// What a tile is (MV-32): a picture a stream is routed to, or a
/// difference of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileKind {
    Picture,
    Difference,
}

impl TileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TileKind::Picture => "picture",
            TileKind::Difference => "difference",
        }
    }
}

fn tile_kinds(value: &Value) -> Result<BTreeMap<String, TileKind>, String> {
    let Some(map) = value.as_object() else {
        return Err(
            "`tile_kinds` is an object of tile key to \"picture\" or \"difference\"".to_string(),
        );
    };
    map.iter()
        .map(|(key, kind)| match kind.as_str() {
            Some("picture") => Ok((key.clone(), TileKind::Picture)),
            Some("difference") => Ok((key.clone(), TileKind::Difference)),
            _ => Err(format!(
                "`tile_kinds.{key}` is \"picture\" or \"difference\""
            )),
        })
        .collect()
}

fn port(value: &Value, field: &str) -> Result<u16, String> {
    match value.as_u64() {
        Some(port @ 1..=65535) => Ok(port as u16),
        _ => Err(format!("`{field}` is a port, 1 to 65535")),
    }
}

fn group(value: &Value, field: &str) -> Result<Ipv4Addr, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{field}` is an address like 239.20.2.1"))?;
    let address: Ipv4Addr = text
        .trim()
        .parse()
        .map_err(|_| format!("`{field}`: `{text}` is not an address like 239.20.2.1"))?;
    if address.is_unspecified() || address.is_broadcast() {
        return Err(format!(
            "`{field}`: {address} is not somewhere a stream can be sent"
        ));
    }
    // UI-05: any group may be typed, but not the local network control
    // block (RFC 5771) — every host on the segment receives 224.0.0.x and
    // no switch prunes it, so a picture sent there floods the segment. A
    // unicast address stays allowed: a loopback run re-sends to 127.0.0.1.
    if address.octets()[..3] == [224, 0, 0] {
        return Err(format!(
            "`{field}`: {address} is a network control group that every machine on the \
             segment receives. Pick a group outside 224.0.0.x — 239.x.y.z is the usual choice."
        ));
    }
    Ok(address)
}

/// `WIDTHxHEIGHT`, even on both sides (4:2:2 and 4:2:0 both halve the
/// chroma horizontally, and a codec's blocks want the rest).
pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .trim()
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("`{text}` should be a size like 1920x1080"))?;
    let (w, h) = match (w.trim().parse::<u32>(), h.trim().parse::<u32>()) {
        (Ok(w), Ok(h)) => (w, h),
        _ => return Err(format!("`{text}` should be a size like 1920x1080")),
    };
    if w < 16 || h < 16 || w > MAX_EDGE || h > MAX_EDGE {
        return Err(format!(
            "{w}x{h} is outside what a wall is sent at (16 to {MAX_EDGE} a side)"
        ));
    }
    if w % 2 != 0 || h % 2 != 0 {
        return Err(format!("{w}x{h}: both sides have to be even"));
    }
    Ok((w, h))
}

fn size(value: &Value, field: &str) -> Result<(u32, u32), String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{field}` is a size like \"3840x2160\""))?;
    parse_size(text).map_err(|e| format!("`{field}`: {e}"))
}

/// A number of frames a second, or `"auto"` (or `null`, or `""`) to
/// follow the wall's rate (MV-20).
fn output_fps(value: &Value, field: &str) -> Result<Option<u32>, String> {
    match value {
        Value::Null => return Ok(None),
        Value::String(text) if text.trim().is_empty() || text.trim() == "auto" => return Ok(None),
        _ => {}
    }
    match value.as_u64() {
        Some(fps @ 1..=240) => Ok(Some(fps as u32)),
        _ => Err(format!(
            "`{field}` is whole frames a second, 1 to 240, or \"auto\" to follow the wall's \
             rate"
        )),
    }
}

fn rate(value: &Value) -> Result<Rate, String> {
    match value.as_str().map(str::trim) {
        Some("full") => Ok(Rate::Full),
        Some("half") => Ok(Rate::Half),
        _ => Err("`rate` is \"full\" or \"half\"".to_string()),
    }
}

fn bpp(value: &Value, field: &str) -> Result<f64, String> {
    match value.as_f64() {
        Some(bpp) if bpp > 0.0 && bpp <= 30.0 => Ok(bpp),
        _ => Err(format!(
            "`{field}` is bits per pixel, above 0 — C-01 measured generator content clean at \
             0.4–1.1 and camera content at 4–6"
        )),
    }
}

/// The directory of saved walls, and the one rule for finding it: beside
/// the machine's settings file, wherever that is.
#[derive(Debug, Clone)]
pub struct WallStore {
    dir: PathBuf,
}

impl WallStore {
    /// The walls of the machine whose settings file is `config`.
    pub fn beside(config: &Path) -> Self {
        let parent = config.parent().unwrap_or_else(|| Path::new("."));
        Self {
            dir: parent.join("walls"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where wall `id` is saved.
    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Where the page saves wall `id`'s edited layout.
    pub fn layout_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lmv"))
    }

    /// A layout setting as a path: a relative one is in this directory.
    pub fn resolve(&self, layout: &str) -> PathBuf {
        let path = Path::new(layout);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.dir.join(path)
        }
    }

    /// Every saved wall, in id order. A file that does not read is said
    /// and skipped: one broken wall must not hide the others.
    pub fn list(&self) -> Vec<WallSettings> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut walls: Vec<WallSettings> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()?.to_str()? != "json" {
                    return None;
                }
                let id = path.file_stem()?.to_str()?.to_string();
                id.parse::<u16>().ok()?;
                match self.load(&id) {
                    Ok(Some(wall)) => Some(wall),
                    Ok(None) => None,
                    Err(problem) => {
                        lunalux_log::say!("lunalux-multiview: {problem}");
                        None
                    }
                }
            })
            .collect();
        walls.sort_by_key(|wall| wall.id.as_deref().and_then(|id| id.parse::<u16>().ok()));
        walls
    }

    /// Wall `id`, or `None` if nothing is saved under it.
    pub fn load(&self, id: &str) -> Result<Option<WallSettings>, String> {
        let path = self.path(id);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} is not a wall's settings: {e}", path.display()))?;
        WallSettings::from_json(id, &value)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Find a wall by id, or by name ignoring case.
    pub fn find(&self, which: &str) -> Result<Option<WallSettings>, String> {
        let which = which.trim();
        if which.parse::<u16>().is_ok() {
            return self.load(which);
        }
        Ok(self
            .list()
            .into_iter()
            .find(|wall| wall.name.eq_ignore_ascii_case(which)))
    }

    /// Write a wall down. Written beside and renamed over, so a wall that
    /// is quit mid-save — or a machine that loses power — leaves the old
    /// settings or the new ones, never half of each.
    pub fn save(&self, wall: &WallSettings) -> Result<PathBuf, String> {
        let id = wall
            .id
            .as_deref()
            .ok_or("a wall opened from the command line is not saved")?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot make {}: {e}", self.dir.display()))?;
        let path = self.path(id);
        let staging = self.dir.join(format!(".{id}.json.{}", std::process::id()));
        let text = serde_json::to_string_pretty(&wall.to_json())
            .map_err(|e| format!("writing wall {id}: {e}"))?;
        std::fs::write(&staging, text + "\n")
            .map_err(|e| format!("writing {}: {e}", staging.display()))?;
        std::fs::rename(&staging, &path).map_err(|e| {
            let _ = std::fs::remove_file(&staging);
            format!("saving {}: {e}", path.display())
        })?;
        Ok(path)
    }

    /// The lowest id with nothing saved under it.
    pub fn next_id(&self) -> String {
        let used: Vec<u16> = self
            .list()
            .iter()
            .filter_map(|wall| wall.id.as_deref()?.parse().ok())
            .collect();
        (1..=u16::MAX)
            .find(|n| !used.contains(n) && !self.path(&n.to_string()).exists())
            .unwrap_or(u16::MAX)
            .to_string()
    }

    /// Claim wall `id` for this process: `None` if another process has it
    /// open. Held for as long as the returned lock lives, and released by
    /// the kernel if the process dies, so a crashed wall never leaves its
    /// settings claimed.
    pub fn claim(&self, id: &str) -> Result<Option<WallLock>, String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot make {}: {e}", self.dir.display()))?;
        let path = self.dir.join(format!(".{id}.lock"));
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
        Ok(taken.then_some(WallLock { _file: Some(file) }))
    }
}

/// A wall claimed by this process. The claim ends when this is dropped
/// or the process ends, however it ends.
pub struct WallLock {
    _file: Option<std::fs::File>,
}

impl WallLock {
    /// No claim: what is left once a wall restarting itself has let go of
    /// its own so the process replacing it can take it.
    pub fn none() -> Self {
        Self { _file: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> WallStore {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-mv10-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        WallStore::beside(&dir.join("config.toml"))
    }

    /// MV-20: a wall's rate is saved with it, and an output left on
    /// "auto" follows it — 60, or 30 at half rate — while an output's own
    /// fps wins.
    #[test]
    fn half_rate_is_saved_and_halves_the_outputs_left_on_auto() {
        let store = scratch("mv20-rate");
        let mut wall = WallSettings::new(Some("1"));
        assert_eq!(wall.rate, Rate::Full);
        assert_eq!(
            wall.resend.fps, None,
            "a new wall's outputs follow the rate"
        );
        assert_eq!(wall.resend.fps_at(wall.rate), 60);

        let changed = wall
            .apply(
                &json!({ "rate": "half", "resend20": { "fps": 50 } }),
                Unknown::Refuse,
            )
            .expect("a rate and an fps");
        assert_eq!(changed, vec!["rate".to_string(), "resend20".to_string()]);
        assert_eq!(wall.resend.fps_at(wall.rate), 30, "auto halves");
        assert_eq!(wall.resend20.fps_at(wall.rate), 50, "a chosen fps wins");

        store.save(&wall).expect("saves");
        let back = store.load("1").expect("reads").expect("is there");
        assert_eq!(back, wall);
        assert_eq!(back.to_json()["rate"], json!("half"));
        assert_eq!(back.to_json()["resend"]["fps"], json!("auto"));
        assert_eq!(back.to_json()["resend20"]["fps"], json!(50));

        for auto in [json!("auto"), json!(null), json!("")] {
            wall.apply(&json!({ "resend20": { "fps": auto } }), Unknown::Refuse)
                .expect("auto, null and empty all mean follow the rate");
            assert_eq!(wall.resend20.fps, None);
        }
        let refused = wall
            .apply(&json!({ "rate": "quarter" }), Unknown::Refuse)
            .expect_err("two rates");
        assert!(refused.contains("\"full\" or \"half\""), "{refused}");
    }

    /// V-07: a wall keeps where its window was and how big — with no
    /// position where the window system will not say (Wayland) — and a
    /// file from before V-07 opens where the system puts it.
    #[test]
    fn the_windows_place_is_saved_and_read_back() {
        let store = scratch("v07-window");
        let mut wall = WallSettings::new(Some("1"));
        assert_eq!(wall.window, None);
        assert_eq!(wall.to_json()["window"], Value::Null);
        let changed = wall
            .apply(
                &json!({ "window": { "x": -1200, "y": 40, "width": 1280, "height": 720 } }),
                Unknown::Refuse,
            )
            .expect("a place");
        assert_eq!(changed, vec!["window".to_string()]);
        assert_eq!(
            wall.window,
            Some(WindowPlace {
                position: Some((-1200, 40)),
                size: (1280, 720),
            }),
            "a monitor left of the main one is a negative x"
        );
        store.save(&wall).expect("saves");
        assert_eq!(store.load("1").expect("reads"), Some(wall.clone()));

        wall.apply(
            &json!({ "window": { "width": 960, "height": 540 } }),
            Unknown::Refuse,
        )
        .expect("a size alone, as Wayland gives it");
        assert_eq!(wall.window.map(|w| w.position), Some(None));
        assert_eq!(
            wall.to_json()["window"],
            json!({ "width": 960, "height": 540 })
        );

        for wrong in [
            json!({ "width": 10, "height": 540 }),
            json!({ "x": 5, "width": 960, "height": 540 }),
            json!("big"),
        ] {
            assert!(
                wall.apply(&json!({ "window": wrong }), Unknown::Refuse)
                    .is_err(),
                "{wrong}"
            );
        }
        let old = WallSettings::from_json("1", &json!({ "schema": 2 })).expect("reads");
        assert_eq!(old.window, None);
    }

    /// A file from before MV-20 wrote the only default there was, 60, as
    /// a number. Nobody chose it, so it reads as "auto" and half rate
    /// halves it; any other number was chosen, and stays.
    #[test]
    fn a_schema_1_sixty_is_read_as_auto() {
        let old = json!({
            "schema": 1,
            "resend": { "enabled": true, "fps": 60 },
            "resend20": { "fps": 50 },
        });
        let wall = WallSettings::from_json("1", &old).expect("reads");
        assert_eq!(wall.resend.fps, None);
        assert_eq!(wall.resend20.fps, Some(50));
        assert_eq!(wall.rate, Rate::Full);

        let new = json!({ "schema": 2, "resend": { "fps": 60 } });
        let wall = WallSettings::from_json("1", &new).expect("reads");
        assert_eq!(wall.resend.fps, Some(60), "a schema-2 sixty was chosen");
    }

    /// UI-05: a re-send goes to any group typed — the owner's per-machine
    /// convention, any port — or to a unicast address for a loopback run,
    /// but never into the 224.0.0.x control block.
    #[test]
    fn a_resend_takes_any_group_typed_but_not_the_control_block() {
        let mut wall = WallSettings::new(Some("1"));
        wall.apply(
            &serde_json::json!({ "resend": { "group": "239.21.155.40", "port": 20010 } }),
            Unknown::Refuse,
        )
        .expect("any multicast group");
        assert_eq!(
            wall.resend.group,
            "239.21.155.40".parse::<Ipv4Addr>().unwrap()
        );
        wall.apply(
            &serde_json::json!({ "resend20": { "group": "127.0.0.1" } }),
            Unknown::Refuse,
        )
        .expect("a loopback re-send");
        let refused = wall
            .apply(
                &serde_json::json!({ "resend": { "group": "224.0.0.251" } }),
                Unknown::Refuse,
            )
            .expect_err("mDNS's group");
        assert!(refused.contains("network control group"), "{refused}");
    }

    #[test]
    fn wall_one_keeps_the_keys_and_groups_every_wall_had_before() {
        let one = WallSettings::new(Some("1"));
        assert_eq!(one.key_prefix(), "");
        assert_eq!(one.label_prefix(), "Multiview 1");
        assert_eq!(one.resend_label(), "Multiview 1 · PGM");
        assert_eq!(one.resend20_label(), "Multiview 1 · PGM raw");
        assert_eq!(
            (one.resend.group, one.resend.port),
            ("239.20.2.1".parse().unwrap(), 20000)
        );
        assert_eq!(
            (one.resend20.group, one.resend20.port),
            ("239.20.2.2".parse().unwrap(), 20002)
        );
        assert_eq!(one.page_port, FIRST_PAGE_PORT);
        assert_eq!(one.name, "Multiview 1");
    }

    /// N-28: an output nobody named is named for its wall, and follows a
    /// rename; an old file's `multiview.PGM` was nobody's choice either;
    /// a name the operator typed is kept, and clearing it gives the
    /// default back.
    #[test]
    fn an_output_nobody_named_is_named_for_its_wall() {
        let old = json!({
            "name": "Studio wall",
            "resend": { "label": "multiview2.PGM" },
            "resend20": { "label": "Gallery feed" },
            "resend30": { "label": "multiview2.PGM sound" }
        });
        let mut wall = WallSettings::from_json("2", &old).expect("reads");
        assert_eq!(wall.resend_label(), "Studio wall · PGM");
        assert_eq!(wall.resend20_label(), "Gallery feed");
        assert_eq!(wall.resend30_label(), "Studio wall · PGM sound");
        assert_eq!(wall.label_prefix(), "Studio wall");

        wall.apply(&json!({ "name": "Wall B" }), Unknown::Refuse)
            .expect("renames");
        assert_eq!(wall.resend_label(), "Wall B · PGM");
        wall.apply(&json!({ "resend20": { "label": "" } }), Unknown::Refuse)
            .expect("clears");
        assert_eq!(wall.resend20_label(), "Wall B · PGM raw");
    }

    #[test]
    fn a_second_wall_claims_nothing_the_first_one_has() {
        let (one, two) = (WallSettings::new(Some("1")), WallSettings::new(Some("2")));
        assert_eq!(two.key_prefix(), "wall2/");
        assert_eq!(two.resend_label(), "Multiview 2 · PGM");
        assert_ne!(one.resend.group, two.resend.group);
        assert_ne!(one.resend20.group, two.resend20.group);
        assert_ne!(one.resend.group, two.resend20.group);
        assert_eq!(two.page_port, FIRST_PAGE_PORT + 1);
        assert_eq!(two.name, "Multiview 2");
    }

    /// MV-11: nothing is heard and no sound is sent until somebody says
    /// so, and each wall's sound goes to a group of its own, clear of
    /// every wall's pictures.
    #[test]
    fn a_new_wall_hears_nothing_and_its_sound_has_a_group_of_its_own() {
        let (one, two) = (WallSettings::new(Some("1")), WallSettings::new(Some("2")));
        assert_eq!((one.mix.len(), one.pair), (0, 0));
        assert!(!one.resend30.enabled);
        assert_eq!(one.resend30.shape, Shape::Standard);
        assert_eq!(one.resend30_label(), "Multiview 1 · PGM sound");
        assert_eq!(two.resend30_label(), "Multiview 2 · PGM sound");
        assert_ne!(one.resend30.group, two.resend30.group);
        for picture in [&one.resend, &one.resend20, &two.resend, &two.resend20] {
            for sound in [&one.resend30, &two.resend30] {
                assert_ne!(picture.group, sound.group);
            }
        }
    }

    /// MV-11's `sound` still hears one tile's pair alone — MV-31 writes
    /// it down as the mix it is — and the mix, its pair and the sound
    /// output are saved with the wall and read back as they were.
    #[test]
    fn what_is_heard_and_the_sound_output_read_back_as_saved() {
        let store = scratch("mv11-sound");
        let mut wall = WallSettings::new(Some("1"));
        let changed = wall
            .apply(
                &json!({
                    "sound": "pgm",
                    "pair": 1,
                    "resend30": { "enabled": true, "shape": "sdi-embed", "port": 20010 },
                }),
                Unknown::Refuse,
            )
            .expect("a good change");
        assert_eq!(changed, vec!["mix", "pair", "resend30"]);
        assert_eq!(
            wall.to_json()["mix"],
            json!({ "pgm": { "3": "L", "4": "R" } }),
            "pair 1 is channels 3–4, whichever order the fields came in"
        );
        store.save(&wall).expect("saved");
        let back = store.load("1").expect("reads").expect("there");
        assert_eq!(back, wall);
        assert_eq!(back.resend30.shape, Shape::SdiEmbed);
        assert_eq!(back.resend30.shape.channels(), 16);

        // Nothing heard is `null`, as Viewer's `sound` is.
        wall.apply(&json!({ "sound": null }), Unknown::Refuse)
            .unwrap();
        assert!(wall.mix.is_empty());
        let _ = std::fs::remove_dir_all(store.dir().parent().unwrap());
    }

    /// MV-31: two tiles' channels, each to a side, saved and read back; a
    /// tile with nothing ticked is not in the mix.
    #[test]
    fn a_mix_of_two_tiles_reads_back_as_saved() {
        let store = scratch("mv31-mix");
        let mut wall = WallSettings::new(Some("1"));
        let mix = json!({
            "cam1": { "1": "L", "2": "R" },
            "cam2": { "3": "LR" },
            "cam3": {},
        });
        assert_eq!(
            wall.apply(&json!({ "mix": mix }), Unknown::Refuse).unwrap(),
            vec!["mix"]
        );
        assert_eq!(wall.mix.len(), 2);
        assert_eq!(wall.mix["cam2"], BTreeMap::from([(3, Side::Both)]));
        store.save(&wall).expect("saved");
        assert_eq!(store.load("1").unwrap().unwrap(), wall);
        let _ = std::fs::remove_dir_all(store.dir().parent().unwrap());
    }

    /// MV-11's walls were saved with `sound` and `pair`; they open hearing
    /// what they heard.
    #[test]
    fn a_wall_saved_hearing_one_tile_opens_with_it_in_the_mix() {
        let wall = WallSettings::from_json("1", &json!({ "sound": "pgm", "pair": 2 })).unwrap();
        assert_eq!(wall.mix, pair_alone("pgm", 2, None));
        assert_eq!(wall.mix["pgm"].keys().copied().collect::<Vec<_>>(), [5, 6]);
    }

    /// MV-31: one tile's pair alone, knowing its channels — wrapping round
    /// past the last pair, a lone channel in both ears.
    #[test]
    fn a_tiles_pair_alone_follows_its_channels() {
        let sides = |pair, channels| {
            pair_alone("t", pair, channels)["t"]
                .iter()
                .map(|(c, s)| (*c, *s))
                .collect::<Vec<_>>()
        };
        assert_eq!(sides(0, Some(16)), [(1, Side::Left), (2, Side::Right)]);
        assert_eq!(sides(7, Some(16)), [(15, Side::Left), (16, Side::Right)]);
        assert_eq!(sides(8, Some(16)), [(1, Side::Left), (2, Side::Right)]);
        assert_eq!(sides(0, Some(1)), [(1, Side::Both)]);
        assert_eq!(sides(1, Some(3)), [(3, Side::Both)]);
        assert_eq!(sides(40, None), [(63, Side::Left), (64, Side::Right)]);
    }

    /// MV-11: a shape, a pair and a sound output setting that are not
    /// things are refused by name, and nothing moves.
    #[test]
    fn a_bad_sound_setting_is_refused_by_name() {
        let mut wall = WallSettings::new(Some("1"));
        for (patch, says) in [
            (json!({ "resend30": { "shape": "surround" } }), "sdi-embed"),
            (json!({ "pair": 40 }), "`pair`"),
            (json!({ "mix": { "pgm": { "17": "C" } } }), "`mix.pgm.17`"),
            (json!({ "mix": { "pgm": { "0": "L" } } }), "1 to 64"),
            (json!({ "mix": ["pgm"] }), "`mix` is an object"),
            (
                json!({ "resend30": { "size": "1920x1080" } }),
                "resend30.size",
            ),
        ] {
            let before = wall.clone();
            let problem = wall.apply(&patch, Unknown::Refuse).expect_err("refused");
            assert!(problem.contains(says), "{problem}");
            assert_eq!(wall, before);
        }
    }

    /// MV-11: the sound and a picture on one destination is refused.
    #[test]
    fn the_sound_and_a_picture_on_one_destination_is_refused() {
        let mut wall = WallSettings::new(Some("1"));
        let group = wall.resend20.group.to_string();
        let problem = wall
            .apply(
                &json!({
                    "resend20": { "enabled": true },
                    "resend30": { "enabled": true, "group": group, "port": 20002 },
                }),
                Unknown::Refuse,
            )
            .expect_err("refused");
        assert!(problem.contains("sound output"), "{problem}");
    }

    #[test]
    fn a_wall_reads_back_as_it_was_saved() {
        let store = scratch("roundtrip");
        let mut wall = WallSettings::new(Some("1"));
        wall.apply(
            &json!({
                "name": "Studio A",
                "layout": "3x3",
                "tile_names": { "1": "Program" },
                "stats": true,
                "fullscreen": true,
                "resend": { "enabled": true, "group": "239.30.1.1", "port": 21000,
                            "size": "3840x2160", "bpp": 2.5 },
            }),
            Unknown::Refuse,
        )
        .expect("a good change");
        store.save(&wall).expect("saved");
        let back = store.load("1").expect("reads").expect("there");
        assert_eq!(back, wall);
        assert_eq!((back.resend.width, back.resend.height), (3840, 2160));
        assert_eq!(
            store.find("studio a").unwrap().unwrap().id.as_deref(),
            Some("1")
        );
        assert_eq!(store.next_id(), "2");
        let _ = std::fs::remove_dir_all(store.dir().parent().unwrap());
    }

    /// N-20 and TR-10: large packets are each output's setting, off by
    /// default, saved with the wall and served in its document; a file
    /// that says nothing reads as off.
    #[test]
    fn large_packets_are_each_outputs_setting_and_saved_with_the_wall() {
        let store = scratch("n20-large");
        let mut wall = WallSettings::new(Some("1"));
        for which in ["resend", "resend20"] {
            assert_eq!(
                wall.to_json()[which]["large_packets"],
                json!(false),
                "{which}"
            );
        }
        assert!(!wall.resend.large_packets && !wall.resend20.large_packets);

        for which in ["resend20", "resend"] {
            let changed = wall
                .apply(
                    &json!({ which: { "large_packets": true } }),
                    Unknown::Refuse,
                )
                .unwrap_or_else(|e| panic!("{which} takes it: {e}"));
            assert_eq!(changed, [which]);
        }
        store.save(&wall).expect("saved");
        let back = store.load("1").expect("reads").expect("there");
        assert!(
            back.resend.large_packets,
            "the compressed output's is saved"
        );
        assert!(back.resend20.large_packets);
        assert_eq!(back, wall);

        let old = WallSettings::from_json(
            "1",
            &json!({ "schema": 2, "resend": { "enabled": true }, "resend20": { "enabled": true } }),
        )
        .expect("an older file");
        assert!(!old.resend.large_packets && !old.resend20.large_packets);
        let _ = std::fs::remove_dir_all(store.dir().parent().unwrap());
    }

    #[test]
    fn a_change_is_all_or_nothing_and_names_what_was_wrong() {
        let mut wall = WallSettings::new(Some("1"));
        let before = wall.clone();
        let problem = wall
            .apply(
                &json!({ "name": "Kept?", "resend": { "size": "1921x1080" } }),
                Unknown::Refuse,
            )
            .expect_err("an odd width");
        assert!(problem.contains("resend.size"), "{problem}");
        assert!(problem.contains("even"), "{problem}");
        assert_eq!(wall, before, "nothing applied, not even the good half");

        for (patch, says) in [
            (json!({ "resend": { "group": "239.1.1" } }), "resend.group"),
            (json!({ "resend20": { "port": 0 } }), "resend20.port"),
            (json!({ "resend": { "bpp": 0 } }), "resend.bpp"),
            (json!({ "resend": { "fps": 0 } }), "resend.fps"),
            (json!({ "labels": "yes" }), "labels"),
            (json!({ "lables": true }), "`lables` is not a wall setting"),
            (json!({ "resend20": { "codec": "x" } }), "resend20.codec"),
        ] {
            let problem = wall.apply(&patch, Unknown::Refuse).expect_err("refused");
            assert!(problem.contains(says), "{patch}: {problem}");
        }
    }

    /// MV-18's per-line switches: each line on its own, the other kept,
    /// and a line that does not exist refused by name.
    #[test]
    fn a_umds_lines_are_switched_one_at_a_time() {
        let mut wall = WallSettings::new(Some("1"));
        assert_eq!(wall.umd, UmdLines::ALL);
        let changed = wall
            .apply(&json!({ "umd": { "address": false } }), Unknown::Refuse)
            .expect("a line switched off");
        assert_eq!(changed, ["umd"]);
        assert_eq!(
            wall.umd,
            UmdLines {
                name: true,
                address: false
            }
        );
        let back = WallSettings::from_json("1", &wall.to_json()).expect("reads back");
        assert_eq!(back.umd, wall.umd);

        let problem = wall
            .apply(&json!({ "umd": { "tally": true } }), Unknown::Refuse)
            .expect_err("no such line");
        assert!(problem.contains("umd.tally"), "{problem}");
        let problem = wall
            .apply(&json!({ "umd": { "name": "no" } }), Unknown::Refuse)
            .expect_err("not a switch");
        assert!(problem.contains("umd.name"), "{problem}");
    }

    #[test]
    fn a_newer_files_extra_fields_are_read_past() {
        let wall = WallSettings::from_json(
            "3",
            &json!({ "schema": 9, "name": "Future", "hologram": true,
                     "resend": { "enabled": true, "warp": 3 } }),
        )
        .expect("reads what it knows");
        assert_eq!(wall.name, "Future");
        assert!(wall.resend.enabled);
        assert_eq!(wall.key_prefix(), "wall3/");
    }

    #[test]
    fn both_outputs_on_one_destination_is_refused() {
        let mut wall = WallSettings::new(Some("1"));
        let problem = wall
            .apply(
                &json!({
                    "resend": { "enabled": true },
                    "resend20": { "enabled": true, "group": "239.20.2.1", "port": 20000 },
                }),
                Unknown::Refuse,
            )
            .expect_err("two streams, one destination");
        assert!(problem.contains("239.20.2.1:20000"), "{problem}");
    }

    #[test]
    fn what_changed_is_reported_by_field() {
        let mut wall = WallSettings::new(Some("1"));
        let changed = wall
            .apply(
                &json!({ "labels": true, "stats": true, "resend": { "fps": 50 } }),
                Unknown::Refuse,
            )
            .expect("fine");
        assert_eq!(changed, vec!["stats".to_string(), "resend".to_string()]);
    }

    #[test]
    fn one_process_holds_a_wall_at_a_time() {
        let store = scratch("claim");
        let first = store.claim("1").expect("claims").expect("free");
        assert!(store.claim("1").expect("asks").is_none(), "already held");
        assert!(
            store.claim("2").expect("asks").is_some(),
            "another wall is free"
        );
        drop(first);
        // Released at once — unless another thread of this test binary is
        // spawning a process at that moment: the child holds a copy of
        // every descriptor until its exec closes it, and a copy holds an
        // flock. So "released" is allowed a moment, as the wall's own
        // claim-wait allows it.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let released = loop {
            if store.claim("1").expect("asks").is_some() {
                break true;
            }
            if std::time::Instant::now() > until {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(released, "released");
        let _ = std::fs::remove_dir_all(store.dir().parent().unwrap());
    }

    #[test]
    fn sizes_are_any_even_raster_within_reason() {
        assert_eq!(parse_size("3840x2160"), Ok((3840, 2160)));
        assert_eq!(parse_size(" 2048 X 1080 "), Ok((2048, 1080)));
        assert!(parse_size("1921x1080").is_err());
        assert!(parse_size("99999x10").is_err());
        assert!(parse_size("wide").is_err());
    }
}
