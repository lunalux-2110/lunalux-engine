//! The wall: a layout's tiles, and the two doors a stream reaches one by.
//!
//! [`Wall`] is the layout plus the arithmetic that turns "what is in each
//! tile" into the pair `lunalux_view` wants — a list of sources and a
//! [`Composition`] saying where each of them draws.
//!
//! [`Node`] is the NMOS door. Every tile is registered as a receiver on
//! this machine's node through the loopback registration service (ADR
//! 0022), which is the same door the OBS source goes through (N-03) and
//! the reason this tool hosts no node of its own — ADR 0018 allows exactly
//! one per machine. A controller routing a stream onto a tile arrives here
//! as a desired state to reconcile, never as an edge to catch: a message
//! lost to a dropped connection costs a resync, not a wall showing the
//! wrong picture.
//!
//! # Identity
//!
//! A tile is registered under its **key**, and labelled with its **label**.
//! That split is the whole of this brief's identity criterion:
//!
//! - Keep the key, keep the NMOS UUID — across a relabel, a restart, and a
//!   crash. A controller's saved route to `pgm` still lands tomorrow.
//! - Rename the label and the label moves, the UUID does not (N-03's
//!   semantics, on a tile instead of an OBS source).
//! - Change the key and it is a different tile, which is M6-08's rule and
//!   is what makes "a slot exists before anything is routed to it" true of
//!   a layout file as well.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_node_service::{Build, Client, Counters};
use lunalux_view::app::Patcher;
use lunalux_view::audio::{MixFeed, Side, SoundMix};
use lunalux_view::chrome::ChromeState;
use lunalux_view::layout::{Composition, Layout, Side as DiffSide};
use lunalux_view::source::{self, RunningSource, SdpInput, Sound, SourceSpec};

/// How often the patch thread asks the node service what it has been told.
///
/// The service's own long poll is what makes an activation prompt; this is
/// only the cadence of collecting what it has already delivered, so it is
/// a cheap lock and a `BTreeMap` lookup per tile. A quarter of a second is
/// below what an operator notices and far above what it costs.
const POLL: Duration = Duration::from_millis(250);

/// The name this app registers under. Part of resource identity — the
/// service derives the namespace a tile's key lives in from it — so it
/// must not change between releases.
const APP: &str = "lunalux-multiview";

/// What a tile's sound receiver takes (MV-11): AES67 / ST 2110-30's two
/// sample formats, as Viewer's and the OBS source's audio receivers do.
const AUDIO_MEDIA_TYPES: [&str; 2] = ["audio/L24", "audio/L16"];

/// The wall's mix (MV-31): by tile key, which of its channels — counted
/// from 1 — are summed into the wall's sound, and to which side. A tile
/// is in it only while one of its channels is. Saved as the wall's `mix`.
pub type Mix = BTreeMap<String, BTreeMap<u16, Side>>;

/// What is heard (MV-11, MV-31): decided by the control thread — the
/// operator's matrix, click, key, menu or page — and put into effect by
/// whichever thread next touches the tiles' sounds ([`listen`]).
#[derive(Debug, Default)]
pub struct Listening {
    /// Which tiles' channels are summed, and to which side.
    pub mix: Mix,
    /// Where the sum goes: the speakers' mix, and the sound output's while
    /// there is one.
    pub outlets: Vec<Arc<SoundMix>>,
}

/// [`Listening`], shared by the control thread and the tiles' patch
/// thread.
pub type Ears = Arc<Mutex<Listening>>;

/// How loud each channel of each sound is in the wall's sum (MV-31): by
/// tile key, each channel's gain into the left and the right.
///
/// The headroom rule: a side summing `n` channels gives each `1/n`, so
/// however loud the sources the sum reaches full scale at most — never
/// clips — and one stereo pair alone is heard at unity. Counted over the
/// channels each sound really has: a ticked channel a tile's sound does
/// not carry (or a tile with no sound) takes no share.
pub fn gains(mix: &Mix, channels: &BTreeMap<String, u16>) -> BTreeMap<String, Vec<(f32, f32)>> {
    let present = |key: &str| {
        let have = channels.get(key).copied().unwrap_or(0);
        mix.get(key)
            .into_iter()
            .flatten()
            .filter(move |(channel, _)| **channel >= 1 && **channel <= have)
    };
    let (mut left, mut right) = (0u32, 0u32);
    for key in mix.keys() {
        for (_, side) in present(key) {
            left += u32::from(side.left());
            right += u32::from(side.right());
        }
    }
    let share = |n: u32| if n == 0 { 0.0 } else { 1.0 / n as f32 };
    let (left, right) = (share(left), share(right));
    mix.keys()
        .filter_map(|key| {
            let mut gains = vec![(0.0, 0.0); usize::from(channels.get(key).copied()?)];
            let mut any = false;
            for (channel, side) in present(key) {
                gains[usize::from(*channel) - 1] = (
                    if side.left() { left } else { 0.0 },
                    if side.right() { right } else { 0.0 },
                );
                any = true;
            }
            any.then(|| (key.clone(), gains))
        })
        .collect()
}

/// Put `listening` into effect on every tile's sound: each tile in the mix
/// mixed into the outlets at its gains, every other one received, metered
/// and silent; and the speaker mark on each tile heard, with its meter's
/// mixed channels marked.
///
/// No tile's sound holds the sound device itself any more: the speakers
/// are the wall's ([`lunalux_view::audio::Speakers`]), and play the sum.
pub fn listen(chrome: &ChromeState, listening: &Listening) {
    let sounds = chrome.sounds();
    let channels = sounds
        .iter()
        .map(|(key, sound)| (key.clone(), sound.essence_channels()))
        .collect();
    let gains = gains(&listening.mix, &channels);
    let mut mixed = BTreeMap::new();
    // A lane per sound, in key order: stable while the set of sounds is,
    // and a wall has no more sounds than a mix has lanes.
    for (lane, (key, monitor)) in sounds.iter().enumerate() {
        monitor.set_audible(false);
        let feed = gains
            .get(key)
            .filter(|_| !listening.outlets.is_empty() && lane < SoundMix::LANES);
        match feed {
            Some(gains) => {
                mixed.insert(
                    key.clone(),
                    gains
                        .iter()
                        .enumerate()
                        .filter(|(channel, (l, r))| *channel < 64 && (*l > 0.0 || *r > 0.0))
                        .fold(0u64, |mask, (channel, _)| mask | 1 << channel),
                );
                monitor.set_mix(Some(MixFeed {
                    lane,
                    gains: gains.clone(),
                    mixes: listening.outlets.clone(),
                }));
            }
            None => monitor.set_mix(None),
        }
    }
    chrome.set_mixed(mixed);
}

/// What is in one tile, and which door it came through.
///
/// The door matters, and this is the whole reason it is recorded: a
/// controller's *desired* state for a tile it has never routed to is "not
/// receiving", and acting on that would tear down a stream an operator
/// pasted in by hand. The manual path is permanent and first-class in this
/// project, so NMOS may **fill** a tile that was filled by hand — routing
/// wins, as M6-08 decided — but it may not **empty** one.
#[derive(Clone)]
pub struct Tenant {
    spec: SourceSpec,
    /// True when a controller put this here, so a later deactivation is
    /// this stream's own and may take it away again.
    routed: bool,
    /// What the tile is showing, in words — its UMD's two lines, the
    /// window's and the wire's words exactly (MV-09, MV-18).
    source: String,
    address: Option<String>,
}

impl Tenant {
    /// Something an operator put in this tile from the command line.
    pub fn by_hand(spec: SourceSpec) -> Self {
        Self::of(spec, false)
    }

    /// The description this tile's picture was given, when it was given
    /// one — whose `m=audio`, if it has one, is the tile's sound when none
    /// is routed separately (MV-11).
    fn sdp_text(&self) -> Option<&str> {
        match &self.spec {
            SourceSpec::Live { sdp: Some(sdp), .. } => Some(&sdp.text),
            _ => None,
        }
    }

    fn of(spec: SourceSpec, routed: bool) -> Self {
        Self {
            source: lunalux_view::labels::source_name(&spec),
            address: lunalux_view::labels::source_address(&spec),
            spec,
            routed,
        }
    }

    /// One line naming what is in the tile, for a run log's header.
    pub fn describe(&self) -> String {
        match self.routed {
            true => format!("{} (routed here)", self.spec.describe()),
            false => self.spec.describe(),
        }
    }
}

/// A layout, and what it takes to turn tile contents into a window.
#[derive(Clone)]
pub struct Wall {
    layout: Arc<Layout>,
    iface: Option<String>,
    /// Where a tile looks for a decoder when a controller routes a
    /// *compressed* stream to it (MV-02). `None` is the operator's own
    /// codec directory.
    codec_dir: Option<std::path::PathBuf>,
    /// What this wall's tile keys start with on the machine's node (MV-10):
    /// nothing for the first wall, which keeps the keys every wall had
    /// before there could be two, and `wall2/` and so on after it.
    key_prefix: String,
    /// What a controller's list calls this wall's tiles, before each
    /// tile's name: the wall's name (N-28).
    label_prefix: String,
    /// What the window is called, when the wall has a name of its own.
    name: Option<String>,
}

/// What a controller calls tile `label` of the wall called `wall`:
/// `Multiview 1 · Tile 3`, the wall's name and the tile's own as the
/// operator set them (N-28). The machine's name goes in front, put there
/// by the node service — `studio-mac · Multiview 1 · Tile 3` — so a
/// controller's narrow column cuts the end of the name, never the machine.
/// The wall's name says what kind of destination it is, as M6-08's
/// literal `multiview.` once did.
pub fn node_label(wall: &str, label: &str) -> String {
    format!("{wall} · {label}")
}

impl Wall {
    pub fn new(
        layout: Layout,
        iface: Option<String>,
        codec_dir: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            layout: Arc::new(layout),
            iface,
            codec_dir,
            key_prefix: String::new(),
            label_prefix: "Multiview".to_string(),
            name: None,
        }
    }

    /// The same wall under a saved wall's identity and name (MV-10).
    pub fn named(mut self, name: &str, key_prefix: &str, label_prefix: &str) -> Self {
        self.name = Some(name.to_string());
        self.key_prefix = key_prefix.to_string();
        self.label_prefix = label_prefix.to_string();
        self
    }

    /// The same wall with its tiles called for `label_prefix` — the wall's
    /// name — and its window's title left as it was.
    pub fn labelled(mut self, label_prefix: &str) -> Self {
        self.label_prefix = label_prefix.to_string();
        self
    }

    /// The same wall with a different layout: tiles whose keys survive are
    /// the same tiles, with the same routes.
    pub fn with_layout(&self, layout: Layout) -> Self {
        Self {
            layout: Arc::new(layout),
            ..self.clone()
        }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn tile_keys(&self) -> Vec<&str> {
        self.layout.tiles().iter().map(|tile| tile.key()).collect()
    }

    /// What the window is called.
    pub fn title(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        match self.layout.name() {
            Some(name) => format!("LunaLux Multiviewer — {name}"),
            None => format!("LunaLux Multiviewer — {} tiles", self.layout.len()),
        }
    }

    /// A tile's key on the machine's node.
    fn node_key(&self, key: &str) -> String {
        format!("{}{key}", self.key_prefix)
    }

    /// What a controller calls a tile: see [`node_label`].
    fn node_label(&self, label: &str) -> String {
        node_label(&self.label_prefix, label)
    }

    /// A tile's sound receiver's key: its picture's, `/audio` after it —
    /// the shape Viewer's windows and the OBS source use (V-06, N-10).
    fn audio_key(&self, key: &str) -> String {
        format!("{}/audio", self.node_key(key))
    }

    /// Every place a controller can route a picture to, in order (MV-32):
    /// each tile that is not a difference tile, then each difference
    /// tile's A and B.
    fn places(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.layout.place_count()).filter(|&place| self.layout.takes_stream(place))
    }

    /// The place a command line's `--tile` names (MV-32): a tile's key,
    /// or a difference tile's key with `/a` or `/b` after it.
    pub fn place_named(&self, name: &str) -> Result<usize, String> {
        let layout = &self.layout;
        let (key, side) = match name.rsplit_once('/') {
            Some((key, side)) if DiffSide::from_key(side).is_some() => {
                (key, DiffSide::from_key(side))
            }
            _ => (name, None),
        };
        let index = layout.index_of(key).ok_or_else(|| {
            format!(
                "this layout has no tile called `{key}`. It has: {}",
                self.tile_keys().join(", ")
            )
        })?;
        match (layout.tiles()[index].is_difference(), side) {
            (false, None) => Ok(index),
            (true, Some(side)) => Ok(layout.side_place(index, side).unwrap_or(index)),
            (true, None) => Err(format!(
                "tile `{key}` shows a difference and takes no stream of its own; give its \
                 inputs theirs: `{key}/a` and `{key}/b`"
            )),
            (false, Some(_)) => Err(format!(
                "tile `{key}` is not a difference tile, so it has no A or B; give it a stream \
                 as `{key}`"
            )),
        }
    }

    /// The tile key and side of place `place`: what it is known by across
    /// a change of layout.
    fn place_id(&self, place: usize) -> Option<(String, Option<DiffSide>)> {
        let (tile, side) = self.layout.place(place)?;
        Some((self.layout.tiles()[tile].key().to_string(), side))
    }

    /// Place `place`'s picture receiver's key on the machine's node: a
    /// tile's own, or a difference tile's with `/a` or `/b` after it.
    fn place_key(&self, place: usize) -> Option<String> {
        let (key, side) = self.place_id(place)?;
        Some(match side {
            None => self.node_key(&key),
            Some(side) => format!("{}/{}", self.node_key(&key), side.key()),
        })
    }

    /// What place `place` is called: a tile's label, or a difference
    /// tile's with ` · A` or ` · B` after it.
    fn place_label(&self, place: usize) -> Option<String> {
        let (tile, side) = self.layout.place(place)?;
        let label = self.layout.tiles()[tile].label();
        Some(match side {
            None => label.to_string(),
            Some(side) => format!("{label} · {}", side.letter()),
        })
    }

    /// What a tile's picture receiver says it is (MV-11: one sentence per
    /// tile). Bench's audio-follow pairs a picture receiver with its sound
    /// by the channel's name — the description up to any `/` — so each
    /// tile's has to be its own, and its sound's is the same with `/Audio`
    /// after it. A `/` inside a name would cut that short, so it is not
    /// written as one.
    fn description(&self, label: &str) -> String {
        format!(
            "A tile of the LunaLux multiviewer on this machine ({}): {}",
            self.title().replace('/', "-"),
            label.replace('/', "-")
        )
    }

    /// Turn "what is in each tile" into the sources to start and the
    /// composition that says where each one draws.
    ///
    /// `filled` is one entry per place ([`Layout::place`]): per tile, in
    /// layout order, then each difference tile's A and B. An empty tile
    /// contributes no source at all — which is the honest thing, because a
    /// tile nothing has been routed to should cost no receive capacity,
    /// not receive from nowhere.
    pub fn compose(
        &self,
        filled: &[Option<Tenant>],
    ) -> Result<(Vec<SourceSpec>, Composition), String> {
        let mut specs = Vec::new();
        let mut place_of_stream = Vec::new();
        for (place, tenant) in filled.iter().enumerate() {
            if let Some(tenant) = tenant {
                specs.push(tenant.spec.clone());
                place_of_stream.push(place);
            }
        }
        let composition = Composition::new((*self.layout).clone(), place_of_stream)?;
        Ok((specs, composition))
    }

    /// The spec for a stream a controller described with an SDP.
    /// `name` is what the network calls the sender, when the activation
    /// said (MV-18).
    fn spec_for_sdp(&self, what: String, text: String, name: Option<String>) -> SourceSpec {
        SourceSpec::Live {
            sdp: Some(SdpInput { what, text, name }),
            addr: None,
            port: None,
            width: None,
            height: None,
            payload_type: None,
            iface: self.iface.clone(),
            codec_dir: self.codec_dir.clone(),
        }
    }
}

/// What one tile is showing, for the wall's settings page and its API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TileStatus {
    pub key: String,
    pub label: String,
    /// What is in it, in words; `None` for an empty tile.
    pub source: Option<String>,
    /// Where that arrives from: `239.21.10.1:5004 · 10.0.0.2` (MV-18).
    pub address: Option<String>,
    /// Whether a controller put it there (rather than the command line).
    pub routed: bool,
    pub packets: u64,
    pub lost: u64,
    pub damaged: u64,
    /// For a difference tile (MV-32), what is in its A and B — each a
    /// receiver of its own. The fields above are empty for one.
    pub difference: Option<[Input; 2]>,
    /// MV-11: its sound's channels — none when it has no sound — and its
    /// packets received and lost.
    pub sound_channels: u16,
    pub sound_packets: u64,
    pub sound_lost: u64,
}

/// What is in one input of a difference tile (MV-32).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Input {
    pub source: Option<String>,
    pub address: Option<String>,
    pub routed: bool,
    pub packets: u64,
    pub lost: u64,
    pub damaged: u64,
}

/// Every tile's [`TileStatus`], published by the patch thread for anyone
/// who asks — the settings page reads it without reaching into the wall.
pub type Board = Arc<Mutex<Vec<TileStatus>>>;

/// Something to do to the tiles while the wall is up (MV-10).
pub enum Change {
    /// A new layout, or the same one with tiles renamed.
    Wall(Wall),
    /// The window has drawn its first frame: start the tiles it opened
    /// without, with room for this many (MV-26). See [`start_tiles`].
    Open { room: usize },
}

/// This wall's tiles, advertised on the machine's node.
pub struct Node {
    client: Arc<Client>,
    stop: Arc<AtomicBool>,
    patcher: Sender<Patcher>,
    changes: Sender<Change>,
    thread: Option<JoinHandle<()>>,
}

impl Node {
    /// Register every tile and start the thread that reconciles what
    /// controllers ask for.
    ///
    /// Never fails and never blocks. With no node service running this is
    /// a wall with no NMOS presence and a sentence saying so — and the
    /// manual door still works, which is the whole of ADR 0022's "with no
    /// host present, an app has no NMOS presence but still works".
    pub fn attach(
        wall: Wall,
        port: u16,
        filled: Vec<Option<Tenant>>,
        board: Board,
        chrome: Arc<ChromeState>,
        ears: Ears,
    ) -> Self {
        // Saying its build (N-18), so the engine's Machines page can show
        // a wall left running from an older install.
        let client = Arc::new(Client::attach_as(
            APP,
            &std::process::id().to_string(),
            Build::of_library(lunalux_log::BUILD),
            port,
        ));
        // What a tile can be given (MV-07): asked of the codec directory a
        // routed tile finds its decoder in, the way Bench's viewer slots
        // ask it. Without it a tile advertised `video/raw` alone, and a
        // controller greyed out the PyroWave sender this wall decodes.
        // Read once, at start: a codec installed later is advertised from
        // the next start.
        let media_types = lunalux_codec_host::decodable_media_types(wall.codec_dir.as_deref());
        lunalux_log::say!("lunalux-multiview: tiles accept {}", media_types.join(", "));
        register(&client, &wall, &media_types);
        // Deliberately nothing else is reported here. A receiver that has
        // just been registered is already not receiving, and saying so
        // before the registration has reached the service is a race that
        // can only produce a fault message about a key the node does not
        // know yet.

        let stop = Arc::new(AtomicBool::new(false));
        let (patcher_tx, patcher_rx) = mpsc::channel::<Patcher>();
        let (changes_tx, changes_rx) = mpsc::channel::<Change>();
        publish(&board, &wall, &filled, None, &BTreeMap::new());
        let thread = {
            let client = Arc::clone(&client);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("lunalux-multiview-patch".into())
                .spawn(move || {
                    // Parked until the window exists. A patch before there
                    // is a window to patch would be applied to nothing.
                    let Ok(patcher) = patcher_rx.recv() else {
                        return;
                    };
                    let mut tiles = Tiles {
                        wall,
                        media_types,
                        filled,
                        board,
                        chrome,
                        ears,
                        sound_routes: BTreeMap::new(),
                        sounds: BTreeMap::new(),
                        refused: BTreeMap::new(),
                    };
                    patch_loop(&mut tiles, &client, &stop, &patcher, &changes_rx);
                    // The sounds go with the thread that owns them — off
                    // the engine before the window's teardown takes it.
                    tiles.chrome.set_sounds(BTreeMap::new());
                    tiles.sounds.clear();
                })
                .ok()
        };
        Self {
            client,
            stop,
            patcher: patcher_tx,
            changes: changes_tx,
            thread,
        }
    }

    /// How to change the tiles while the wall is up — a new layout, or
    /// tiles renamed (MV-10). Never blocks: the patch thread applies a
    /// change on its next turn, which is a quarter of a second at most.
    pub fn changer(&self) -> Sender<Change> {
        self.changes.clone()
    }

    /// The line the no-signal card shows about this machine's NMOS
    /// presence — V-01's identity line, filled in from the node.
    pub fn identity(&self) -> Option<String> {
        let presence = self.client.presence();
        Some(match presence.node_label {
            Some(label) => format!("{label} · multiviewer tiles are routable over NMOS"),
            None => presence.note.lines().next()?.to_string(),
        })
    }

    /// How the window, once it exists, reaches the patch thread.
    ///
    /// A sender rather than a method that takes `self`, because the caller
    /// keeps the [`Node`]: dropping it is what takes the tiles off the
    /// machine's node at the end of a run, and a handle moved into the
    /// window's start-up closure could not be dropped at the right moment.
    pub fn patcher_sender(&self) -> Sender<Patcher> {
        self.patcher.clone()
    }
}

impl Drop for Node {
    /// Ends the patch thread and gives the lease back, so a wall that was
    /// quit leaves no tiles behind on the machine's node. A wall that was
    /// killed leaves them until the lease expires, which is the same
    /// promise every other client of the service makes (R-35).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Our end of the channel goes first: a patch thread still parked
        // for a window that never opened wakes to a closed channel and
        // ends, instead of the join below waiting on it for ever.
        let (closed, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.patcher, closed));
        let (closed, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.changes, closed));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Advertise every tile of `wall` on the node — or re-advertise it, which
/// is how a renamed tile's new label reaches a controller: same key, same
/// NMOS resource, new label.
///
/// A difference tile (MV-32) is two receivers, its A and B —
/// `Multiview 1 · Difference · A` — and has no sound.
fn register(client: &Client, wall: &Wall, media_types: &[String]) {
    let accepted: Vec<&str> = media_types.iter().map(String::as_str).collect();
    for place in wall.places() {
        let (Some(key), Some(label)) = (wall.place_key(place), wall.place_label(place)) else {
            continue;
        };
        client.register_receiver_accepting(
            &key,
            &wall.node_label(&label),
            &wall.description(&label),
            wall.iface.as_deref(),
            &accepted,
        );
    }
    for tile in wall.layout().tiles() {
        if tile.is_difference() {
            continue;
        }
        let description = wall.description(tile.label());
        // MV-11: its sound, beside it — `<tile>/Audio`, the converter's own
        // spelling, so Bench's audio-follow routes a converter's sound
        // with its picture.
        client.register_receiver_accepting(
            &wall.audio_key(tile.key()),
            &format!("{}/Audio", wall.node_label(tile.label())),
            &format!("{description}/Audio"),
            wall.iface.as_deref(),
            &AUDIO_MEDIA_TYPES,
        );
    }
}

/// What the patch thread keeps between turns.
struct Tiles {
    wall: Wall,
    media_types: Vec<String>,
    /// One entry per tile of `wall`, in layout order.
    filled: Vec<Option<Tenant>>,
    board: Board,
    /// MV-11: the window's chrome, which draws each tile's meter and the
    /// speaker mark, and what is heard.
    chrome: Arc<ChromeState>,
    ears: Ears,
    /// MV-11: the sound a controller routed to each tile's sound receiver,
    /// by tile key — kept across a layout change like the picture's.
    sound_routes: BTreeMap<String, String>,
    /// MV-11: each tile's sound, received, by key.
    sounds: BTreeMap<String, Sound>,
    /// MV-11: a sound this machine would not receive, by tile key, so it
    /// is said once rather than every turn.
    refused: BTreeMap<String, String>,
}

/// A controller's activations, reconciled onto the wall until the window
/// goes away — and, since MV-10, the operator's changes to the tiles
/// themselves.
fn patch_loop(
    tiles: &mut Tiles,
    client: &Client,
    stop: &AtomicBool,
    patcher: &Patcher,
    changes: &Receiver<Change>,
) {
    // Said once, attached or not. "This machine has no node service
    // running, so nothing can route to these tiles" is exactly as
    // important to an operator as the good news, and ADR 0022 asks for it
    // to be stated plainly rather than left to be discovered from the
    // other end.
    let mut said_presence = false;
    let said_by = std::time::Instant::now() + Duration::from_secs(3);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        report_tiles(tiles, client, patcher);
        if !said_presence {
            let presence = client.presence();
            if presence.attached || std::time::Instant::now() >= said_by {
                lunalux_log::say!("lunalux-multiview: {}", presence.note.replace('\n', " · "));
                said_presence = true;
            }
        }

        let mut changed = false;
        let mut open = None;
        while let Ok(change) = changes.try_recv() {
            match change {
                Change::Wall(wall) => {
                    relayout(tiles, client, wall);
                    changed = true;
                }
                Change::Open { room } => open = Some(room),
            }
        }
        // MV-26: the tiles the window opened without, started now that it
        // has drawn — and with them anything routed while it was opening.
        if let Some(room) = open {
            match start_tiles(&tiles.wall, &tiles.filled, room, false) {
                Ok((sources, composition)) => {
                    if !patcher.patch(sources, composition) {
                        return;
                    }
                    changed = false;
                }
                Err(problem) => {
                    lunalux_log::say!("lunalux-multiview: cannot show the wall's tiles — {problem}")
                }
            }
        }

        let wall = &tiles.wall;
        let filled = &mut tiles.filled;
        for index in wall.places().collect::<Vec<_>>() {
            let (Some(node_key), Some(label)) = (wall.place_key(index), wall.place_label(index))
            else {
                continue;
            };
            let Some(change) = client.take_change(&node_key) else {
                continue;
            };
            match (change.receiving, change.sdp) {
                (true, Some(sdp)) => {
                    let spec = wall.spec_for_sdp(
                        format!("routed to {}", node_key),
                        sdp,
                        change.sender_name,
                    );
                    // The words the wall itself draws for this tile (MV-09),
                    // so the page and the picture say the same thing.
                    let tenant = Tenant::of(spec, true);
                    lunalux_log::say!(
                        "lunalux-multiview: tile {} ← {}{}",
                        label,
                        tenant.source,
                        tenant
                            .address
                            .as_deref()
                            .map(|address| format!(" ({address})"))
                            .unwrap_or_default()
                    );
                    filled[index] = Some(tenant);
                    changed = true;
                }
                (true, None) => {
                    // IS-05 allows staging transport parameters with no
                    // description. That is enough to join a group and not
                    // enough to decode a picture, so the tile says what is
                    // missing rather than going black with no explanation.
                    lunalux_log::say!(
                        "lunalux-multiview: tile {} was activated with transport parameters but no \
                         SDP, so there is nothing to decode; the tile stays as it was",
                        label
                    );
                    client.receiver_closed(&node_key);
                }
                (false, _) => {
                    // Only a stream a controller put here may be taken away
                    // by one. A tile filled from the command line stays
                    // filled: the node's desired state for a tile it has
                    // never routed to is "not receiving", and obeying that
                    // would empty a wall an operator had just set up.
                    match filled[index].as_ref().map(|tenant| tenant.routed) {
                        Some(true) => {
                            filled[index] = None;
                            lunalux_log::say!("lunalux-multiview: tile {} cleared", label);
                            client.receiver_closed(&node_key);
                            changed = true;
                        }
                        Some(false) => lunalux_log::say!(
                            "lunalux-multiview: tile {} was deactivated over NMOS, but what is in \
                             it was put there by hand, so it stays; route a stream here to replace it",
                            label
                        ),
                        None => client.receiver_closed(&node_key),
                    }
                }
            }
        }
        take_sound_routes(tiles, client);

        if changed {
            match rebuild(&tiles.wall, patcher.showing().as_ref(), &tiles.filled) {
                Ok((sources, composition)) => {
                    if !patcher.patch(sources, composition) {
                        // The window has gone. Nothing left to patch.
                        return;
                    }
                }
                Err(problem) => {
                    // A stream a controller described that this machine
                    // cannot actually receive. Say which, and leave the
                    // wall alone rather than tearing down the tiles that
                    // are working.
                    lunalux_log::say!("lunalux-multiview: cannot show that — {problem}");
                }
            }
        }
        reconcile_sounds(tiles, patcher);
    }
}

/// MV-11: what controllers have asked of each tile's sound receiver.
fn take_sound_routes(tiles: &mut Tiles, client: &Client) {
    for tile in tiles.wall.layout().tiles() {
        if tile.is_difference() {
            continue;
        }
        let key = tiles.wall.audio_key(tile.key());
        let Some(change) = client.take_change(&key) else {
            continue;
        };
        match (change.receiving, change.sdp) {
            (true, Some(sdp)) => {
                lunalux_log::say!(
                    "lunalux-multiview: tile {} hears a routed sound",
                    tile.label()
                );
                tiles.sound_routes.insert(tile.key().to_string(), sdp);
            }
            (true, None) | (false, _) => {
                if tiles.sound_routes.remove(tile.key()).is_some() {
                    lunalux_log::say!("lunalux-multiview: tile {} has no sound now", tile.label());
                }
                client.receiver_closed(&key);
            }
        }
    }
}

/// MV-11: open each tile's sound, keep it, or close it, as what is routed
/// says — a sound routed to its sound receiver, or failing that its
/// picture's own `m=audio` — and hear the one chosen.
///
/// Opened on the engine the pictures share, never made audible here: what
/// is heard is [`listen`]'s to say, and it is said once the set of sounds
/// has changed.
fn reconcile_sounds(tiles: &mut Tiles, patcher: &Patcher) {
    let mut wanted: BTreeMap<String, (String, Option<String>, String)> = BTreeMap::new();
    for (index, tile) in tiles.wall.layout().tiles().iter().enumerate() {
        if tile.is_difference() {
            continue;
        }
        let picture = tiles
            .filled
            .get(index)
            .and_then(Option::as_ref)
            .and_then(Tenant::sdp_text)
            .map(str::to_string);
        let sound = tiles.sound_routes.get(tile.key()).cloned().or_else(|| {
            picture
                .as_ref()
                .filter(|text| text.contains("m=audio"))
                .cloned()
        });
        if let Some(sound) = sound {
            wanted.insert(
                tile.key().to_string(),
                (sound, picture, tile.label().to_string()),
            );
        }
    }

    let had = tiles.sounds.len();
    tiles.sounds.retain(|key, sound| {
        wanted
            .get(key)
            .is_some_and(|(text, _, _)| text == sound.text())
    });
    tiles
        .refused
        .retain(|key, text| wanted.get(key).is_some_and(|(wanted, _, _)| wanted == text));
    let mut changed = tiles.sounds.len() != had;

    let showing = patcher.showing();
    for (key, (text, picture, label)) in wanted {
        if tiles.sounds.contains_key(&key) || tiles.refused.get(&key) == Some(&text) {
            continue;
        }
        match showing.open_sound(
            &text,
            picture.as_deref(),
            label.clone(),
            false,
            tiles.wall.iface.as_deref(),
        ) {
            Ok(sound) => {
                lunalux_log::say!(
                    "lunalux-multiview: tile {label} — sound, {} channels",
                    sound.monitor().essence_channels()
                );
                tiles.sounds.insert(key, sound);
                changed = true;
            }
            Err(problem) => {
                lunalux_log::say!("lunalux-multiview: tile {label}: {problem}");
                tiles.refused.insert(key, text);
            }
        }
    }
    if changed {
        tiles.chrome.set_sounds(
            tiles
                .sounds
                .iter()
                .map(|(key, sound)| (key.clone(), Arc::clone(sound.monitor())))
                .collect(),
        );
        listen(
            &tiles.chrome,
            &tiles.ears.lock().unwrap_or_else(|p| p.into_inner()),
        );
    }
}

/// Take a new layout while the wall is up (MV-10).
///
/// A tile is its key: one whose key is in both layouts keeps what it was
/// showing and its route, wherever it now sits and whatever it is now
/// called. A tile that is gone is put away rather than deleted — its
/// route is kept by the node, so going from a 3x3 to a 2x2 and back
/// brings tiles 5 to 9 back routed, which is what an operator trying
/// layouts on a live wall expects. New tiles arrive empty.
///
/// MV-32: a difference tile's A and B are kept by its key and side. A
/// tile that changed kind — made a difference tile, or a picture tile
/// again — has new receivers: the old ones leave the network like a tile
/// that went.
fn relayout(tiles: &mut Tiles, client: &Client, wall: Wall) {
    let old = std::mem::replace(&mut tiles.wall, wall);
    let new = &tiles.wall;
    let mut filled = vec![None; new.layout().place_count()];
    for place in old.places() {
        let Some(id) = old.place_id(place) else {
            continue;
        };
        let to = new
            .places()
            .find(|&to| new.place_id(to).as_ref() == Some(&id));
        match to {
            Some(to) => filled[to] = tiles.filled.get_mut(place).and_then(Option::take),
            None => {
                if let Some(key) = old.place_key(place) {
                    client.leave(&key);
                }
                if id.1.is_none() {
                    client.leave(&old.audio_key(&id.0));
                }
            }
        }
    }
    tiles.filled = filled;
    register(client, &tiles.wall, &tiles.media_types);
    lunalux_log::say!(
        "lunalux-multiview: the wall is now {} tiles ({})",
        tiles.wall.layout().len(),
        tiles
            .wall
            .layout()
            .tiles()
            .iter()
            .map(|tile| tile.label())
            .collect::<Vec<_>>()
            .join(", ")
    );
}

/// Put every tile's status on the board.
fn publish(
    board: &Board,
    wall: &Wall,
    filled: &[Option<Tenant>],
    counters: Option<&[Option<Counters>]>,
    sounds: &BTreeMap<String, Sound>,
) {
    let statuses = wall
        .layout()
        .tiles()
        .iter()
        .enumerate()
        .map(|(index, tile)| {
            let tenant = filled.get(index).and_then(Option::as_ref);
            let meter = counters.and_then(|c| c.get(index).copied().flatten());
            // MV-32: what is in a difference tile's A and B.
            let input = |side: DiffSide| {
                let place = wall.layout().side_place(index, side)?;
                let tenant = filled.get(place).and_then(Option::as_ref);
                let meter = counters.and_then(|c| c.get(place).copied().flatten());
                Some(Input {
                    source: tenant.map(|tenant| tenant.source.clone()),
                    address: tenant.and_then(|tenant| tenant.address.clone()),
                    routed: tenant.is_some_and(|tenant| tenant.routed),
                    packets: meter.map_or(0, |m| m.packets),
                    lost: meter.map_or(0, |m| m.packets_lost),
                    damaged: meter.map_or(0, |m| m.frames_damaged),
                })
            };
            TileStatus {
                key: tile.key().to_string(),
                label: tile.label().to_string(),
                source: tenant.map(|tenant| tenant.source.clone()),
                address: tenant.and_then(|tenant| tenant.address.clone()),
                routed: tenant.is_some_and(|tenant| tenant.routed),
                packets: meter.map_or(0, |m| m.packets),
                lost: meter.map_or(0, |m| m.packets_lost),
                damaged: meter.map_or(0, |m| m.frames_damaged),
                difference: input(DiffSide::A)
                    .zip(input(DiffSide::B))
                    .map(|(a, b)| [a, b]),
                sound_channels: sounds
                    .get(tile.key())
                    .map_or(0, |sound| sound.monitor().essence_channels()),
                sound_packets: sounds
                    .get(tile.key())
                    .map_or(0, |sound| sound.monitor().snapshot().session.rx.packets),
                sound_lost: sounds
                    .get(tile.key())
                    .map_or(0, |sound| sound.monitor().snapshot().session.packets_lost),
            }
        })
        .collect();
    *board
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = statuses;
}

/// What every tile is getting, sampled for the node service (N-13): the
/// running totals of the stream drawn in it, or nothing for a tile with
/// nothing in it. The client turns them into each tile's once-a-second
/// report, so a controller sees a tile patched to a live sender that
/// receives nothing as **no signal** rather than as "receiving".
///
/// A tile is matched to its stream by what it asked for, not by position:
/// a tile a controller described that this machine could not receive has
/// no stream, and says so, rather than borrowing its neighbour's.
fn report_tiles(tiles: &Tiles, client: &Client, patcher: &Patcher) {
    let showing = patcher.showing();
    // One per place, as `filled` is (MV-32): a difference tile's own is
    // always empty, and its A and B are counted like tiles.
    let mut all = vec![None; tiles.filled.len()];
    for place in tiles.wall.places() {
        let Some(key) = tiles.wall.place_key(place) else {
            continue;
        };
        let counters = tiles
            .filled
            .get(place)
            .and_then(Option::as_ref)
            .and_then(|tenant| {
                showing
                    .streams()
                    .iter()
                    .find(|stream| stream.spec() == &tenant.spec)
                    .map(|stream| counters(stream))
            });
        client.receiver_counters(&key, counters);
        if let Some(slot) = all.get_mut(place) {
            *slot = counters;
        }
    }
    for tile in tiles.wall.layout().tiles() {
        if tile.is_difference() {
            continue;
        }
        // MV-11: its sound's, for N-14's audio report — packets for
        // frames, the meter's unit for a sound.
        let sound = tiles.sounds.get(tile.key()).map(|sound| {
            let session = sound.monitor().snapshot().session;
            Counters {
                payload_bytes: session.rx.bytes,
                packets: session.rx.packets,
                frames: session.packets_delivered,
                packets_lost: session.packets_lost,
                frames_damaged: 0,
                raster_mismatch: None,
                two_senders: None,
                picture: None,
            }
        });
        client.receiver_counters(&tiles.wall.audio_key(tile.key()), sound);
    }
    publish(
        &tiles.board,
        &tiles.wall,
        &tiles.filled,
        Some(&all),
        &tiles.sounds,
    );
}

/// One stream's running totals. A compressed stream's own counters where
/// it has them: its frame count is every frame delivered, damaged or not,
/// where the shared snapshot's mapping would count a damaged one twice.
fn counters(stream: &RunningSource) -> Counters {
    match stream.coded_stats() {
        Some(coded) => Counters {
            payload_bytes: coded.rx.bytes,
            packets: coded.rx.packets,
            frames: coded.frames_delivered,
            packets_lost: coded.packets_lost,
            frames_damaged: coded.frames_damaged,
            raster_mismatch: None,
            two_senders: coded.two_senders,
            picture: Some(picture(stream)),
        },
        None => {
            let stats = stream.stats();
            Counters {
                payload_bytes: stats.rx.bytes,
                packets: stats.rx.packets,
                frames: stats.frames_completed + stats.frames_damaged,
                packets_lost: stats.packets_lost,
                frames_damaged: stats.frames_damaged,
                raster_mismatch: stats.raster_mismatch,
                two_senders: stats.two_senders,
                picture: Some(picture(stream)),
            }
        }
    }
}

/// TOOL-09: the screen's dropouts, as the render thread counted them.
fn picture(stream: &RunningSource) -> lunalux_node_service::Picture {
    let count = stream.picture().snapshot(std::time::Instant::now());
    lunalux_node_service::Picture {
        dropouts: count.dropouts,
        not_drawn: count.not_drawn,
        black_ms: count.black_ms,
        black_now: count.black_now,
    }
}

/// Work out what the wall should now be showing, and **change only the
/// tiles that changed** (MV-03).
///
/// This is where MV-01's deviation was, and what replaced it. That version
/// built a second engine and swapped, because `lunalux-net` had no way to
/// add a flow to a running tap — so every tile that was already showing
/// something went dark for a moment, and for that moment two engines and
/// two taps existed. On a nine-tile wall routed during a show, that is
/// every other camera blinking because one was patched.
///
/// Now the engine persists for the run and the patch joins one flow and
/// drops another. A tile whose source did not change keeps the very same
/// session — see `RunningSources::patch` — so its delivery is not
/// interrupted, its counters do not restart, and its pacer does not
/// resynchronise.
///
/// Runs on the patch thread, never the window's: joining opens a socket
/// and leaving joins a session's thread, and V-02 forbids either on the
/// thread that owes the mouse an answer.
fn rebuild(
    wall: &Wall,
    showing: &source::RunningSources,
    filled: &[Option<Tenant>],
) -> Result<(source::RunningSources, Composition), String> {
    let (specs, composition) = wall.compose(filled)?;
    // An empty set is fine: every tile empty is a wall waiting to be
    // routed to, which a controller clearing the last tile produces.
    Ok((showing.patch(&specs)?, composition))
}

/// **A wall's tiles start after its window's first frame** (MV-26): the
/// set the wall would have opened with, started the ordinary way —
/// streams that share a source share a flow (V-05), the tap opens on the
/// tiles' own interface, and a `--no-nmos` wall plays its first stream's
/// sound (`sound`) — and handed to the window as a patch. The empty set the
/// window opened with is on an engine of its own, which the window shuts
/// down as it lets go of it.
pub fn start_tiles(
    wall: &Wall,
    filled: &[Option<Tenant>],
    room: usize,
    sound: bool,
) -> Result<(source::RunningSources, Composition), String> {
    let (specs, composition) = wall.compose(filled)?;
    let sources = match sound {
        true => source::start_growable(&specs, room, wall.iface.as_deref())?,
        false => source::start_growable_without_sound(&specs, room, wall.iface.as_deref())?,
    };
    say_streams(&sources);
    Ok((sources, composition))
}

/// [`start_tiles`] on a thread of its own once `opened` fires, for a wall
/// with no node (`--no-nmos`). A wall with a node has its patch thread do
/// it on [`Change::Open`]: only one thread ever patches a window.
///
/// The window's GPU device and first pipelines stall every decoder working
/// while they come up (LX-15: ~90 ms, then ~37 ms, so 2–3 frames dropped
/// per 4K tile on every wall that opened with its tiles live).
pub fn open_after_first_frame(
    wall: Wall,
    filled: Vec<Option<Tenant>>,
    room: usize,
    patcher: Patcher,
    opened: Receiver<()>,
) {
    let spawned = std::thread::Builder::new()
        .name("lunalux-multiview-open".into())
        .spawn(move || {
            if opened.recv().is_err() {
                // The window closed before it drew: nothing to open into.
                return;
            }
            match start_tiles(&wall, &filled, room, true) {
                Ok((sources, composition)) => {
                    patcher.patch(sources, composition);
                }
                Err(problem) => {
                    lunalux_log::say!("lunalux-multiview: cannot show the wall's tiles — {problem}")
                }
            }
        });
    if let Err(e) = spawned {
        lunalux_log::say!("lunalux-multiview: no thread to open the tiles on ({e})");
    }
}

/// What a wall says about its streams as they open: one line each, and
/// the shared tap's buffer once (R-44).
pub fn say_streams(sources: &source::RunningSources) {
    for stream in sources.streams() {
        lunalux_log::say!("lunalux-multiview: {}", stream.description());
    }
    if let Some(note) = sources
        .streams()
        .iter()
        .find_map(|stream| stream.receiver()?.receive_path_note())
    {
        lunalux_log::say!("lunalux-multiview: {note}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MV-31's headroom: each side gives `1/n` to the `n` channels summed
    /// into it, so two stereo tiles are each heard at half and one alone at
    /// unity; a channel in both ears counts on both; a ticked channel the
    /// sound does not carry, and a tile with no sound, take no share.
    #[test]
    fn each_side_shares_full_scale_between_what_is_summed_into_it() {
        let sides = |pairs: &[(u16, Side)]| pairs.iter().copied().collect::<BTreeMap<_, _>>();
        let mix: Mix = BTreeMap::from([
            ("a".to_string(), sides(&[(1, Side::Left), (2, Side::Right)])),
            (
                "b".to_string(),
                sides(&[(3, Side::Left), (4, Side::Right), (9, Side::Left)]),
            ),
            ("c".to_string(), sides(&[(1, Side::Both)])),
            ("gone".to_string(), sides(&[(1, Side::Both)])),
        ]);
        let channels = BTreeMap::from([
            ("a".to_string(), 2),
            ("b".to_string(), 4),
            ("c".to_string(), 1),
        ]);
        let all = gains(&mix, &channels);
        // Left: a1, b3, c1 — three. Right: a2, b4, c1 — three.
        let third = 1.0 / 3.0;
        assert_eq!(all["a"], [(third, 0.0), (0.0, third)]);
        assert_eq!(
            all["b"],
            [(0.0, 0.0), (0.0, 0.0), (third, 0.0), (0.0, third)]
        );
        assert_eq!(all["c"], [(third, third)]);
        assert!(!all.contains_key("gone"), "no sound, no share");
        for side in [0, 1] {
            let sum: f32 = all
                .values()
                .flatten()
                .map(|g| if side == 0 { g.0 } else { g.1 })
                .sum();
            assert!((sum - 1.0).abs() < 1e-6, "never past full scale: {sum}");
        }

        let alone = gains(
            &BTreeMap::from([("a".to_string(), sides(&[(1, Side::Left), (2, Side::Right)]))]),
            &channels,
        );
        assert_eq!(
            alone["a"],
            [(1.0, 0.0), (0.0, 1.0)],
            "one pair alone is unity"
        );
        let nothing_there = gains(
            &BTreeMap::from([("a".to_string(), sides(&[(5, Side::Left)]))]),
            &channels,
        );
        assert!(
            nothing_there.is_empty(),
            "a channel the sound lacks is not mixed"
        );
    }

    /// **A routed tile names the wall's interface** — the coupling RX-01
    /// depends on, and the one that would fail silently.
    ///
    /// An empty wall opens a flow-less tap on the interface it was given,
    /// and a flow is placed on that tap by *matching its interface name*.
    /// So a stream a controller routes in has to arrive carrying the same
    /// name: a spec left as `InterfaceSelector::Default` cannot be placed
    /// on a tap and is refused by name, which on a BPF-backed wall would
    /// mean every controller-routed tile failing while the same wall
    /// worked perfectly on a host with no BPF device.
    ///
    /// `spec_for_sdp` is where the two meet, and this is the assertion
    /// that they agree.
    #[test]
    fn a_stream_routed_by_a_controller_arrives_on_the_walls_interface() {
        let wall = Wall::new(
            Layout::preset("2x2").expect("a built-in layout"),
            Some("en7".to_string()),
            None,
        );
        let spec = wall.spec_for_sdp("routed to tile-0".to_string(), "v=0\r\n".to_string(), None);
        match spec {
            SourceSpec::Live { iface, .. } => assert_eq!(
                iface.as_deref(),
                Some("en7"),
                "a routed tile must arrive on the interface the wall's tap was opened on"
            ),
            other => panic!("a routed stream must be a live one: {other:?}"),
        }
    }

    /// The page says what a routed tile shows in the words the wall draws
    /// on it (MV-09) — both lines of its UMD (MV-18): a LunaLux sender by
    /// the name it carries, anything else by the name the activation says
    /// the network calls it.
    #[test]
    fn a_routed_tile_is_named_as_the_wall_names_it() {
        let wall = Wall::new(Layout::preset("2x2").expect("a preset"), None, None);
        let sdp = "v=0\r\no=- 1 1 IN IP4 10.0.0.12\r\ns=the-brain · Pattern 1\r\nt=0 0\r\n\
                   m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.1/64\r\n\
                   a=rtpmap:96 raw/90000\r\n";
        let tenant = Tenant::of(wall.spec_for_sdp("routed".into(), sdp.into(), None), true);
        assert_eq!(tenant.source, "the-brain · Pattern 1");
        assert_eq!(
            tenant.address.as_deref(),
            Some("239.21.10.1:5004 · 10.0.0.12")
        );

        let converter = "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=SDI 1\r\nt=0 0\r\n\
                         m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
                         a=rtpmap:96 raw/90000\r\n";
        let tenant = Tenant::of(
            wall.spec_for_sdp(
                "routed".into(),
                converter.into(),
                Some("BMD Unit A · SDI 1".into()),
            ),
            true,
        );
        assert_eq!(tenant.source, "BMD Unit A · SDI 1");
        assert_eq!(tenant.address.as_deref(), Some("239.1.1.1:5004 · 10.0.0.2"));
    }

    /// And a wall told no interface passes none on, rather than inventing
    /// one. That is the case where the tap is not opened at all and each
    /// stream keeps its own — the pre-RX-01 fallback, which stays correct
    /// for a standalone viewer.
    #[test]
    fn a_wall_with_no_interface_routes_without_naming_one() {
        let wall = Wall::new(
            Layout::preset("2x2").expect("a built-in layout"),
            None,
            None,
        );
        match wall.spec_for_sdp("routed".to_string(), "v=0\r\n".to_string(), None) {
            SourceSpec::Live { iface, .. } => assert_eq!(iface, None),
            other => panic!("a routed stream must be a live one: {other:?}"),
        }
    }
}
