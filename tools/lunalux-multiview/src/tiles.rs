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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_node_service::{Client, Counters};
use lunalux_view::app::Patcher;
use lunalux_view::layout::{Composition, Layout};
use lunalux_view::source::{self, RunningSource, SdpInput, SourceSpec};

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
}

impl Tenant {
    /// Something an operator put in this tile from the command line.
    pub fn by_hand(spec: SourceSpec) -> Self {
        Self {
            spec,
            routed: false,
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
        match self.layout.name() {
            Some(name) => format!("LunaLux Multiviewer — {name}"),
            None => format!("LunaLux Multiviewer — {} tiles", self.layout.len()),
        }
    }

    /// Turn "what is in each tile" into the sources to start and the
    /// composition that says where each one draws.
    ///
    /// `filled` is one entry per tile, in layout order. An empty tile
    /// contributes no source at all — which is the honest thing, because a
    /// tile nothing has been routed to should cost no receive capacity,
    /// not receive from nowhere.
    pub fn compose(
        &self,
        filled: &[Option<Tenant>],
    ) -> Result<(Vec<SourceSpec>, Composition), String> {
        let mut specs = Vec::new();
        let mut tile_of_stream = Vec::new();
        for (index, tenant) in filled.iter().enumerate() {
            if let Some(tenant) = tenant {
                specs.push(tenant.spec.clone());
                tile_of_stream.push(index);
            }
        }
        let composition = Composition::new((*self.layout).clone(), tile_of_stream)?;
        Ok((specs, composition))
    }

    /// The spec for a stream a controller described with an SDP.
    fn spec_for_sdp(&self, what: String, text: String) -> SourceSpec {
        SourceSpec::Live {
            sdp: Some(SdpInput { what, text }),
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

/// This wall's tiles, advertised on the machine's node.
pub struct Node {
    client: Arc<Client>,
    stop: Arc<AtomicBool>,
    patcher: Sender<Patcher>,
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
    pub fn attach(wall: Wall, port: u16, filled: Vec<Option<Tenant>>) -> Self {
        let client = Arc::new(Client::attach(APP, &std::process::id().to_string(), port));
        // What a tile can be given (MV-07): asked of the codec directory a
        // routed tile finds its decoder in, the way Bench's viewer slots
        // ask it. Without it a tile advertised `video/raw` alone, and a
        // controller greyed out the PyroWave sender this wall decodes.
        // Read once, at start: a codec installed later is advertised from
        // the next start.
        let media_types = lunalux_codec_host::decodable_media_types(wall.codec_dir.as_deref());
        lunalux_log::say!("lunalux-multiview: tiles accept {}", media_types.join(", "));
        let accepted: Vec<&str> = media_types.iter().map(String::as_str).collect();
        for tile in wall.layout().tiles() {
            client.register_receiver_accepting(
                tile.key(),
                &label_for(tile.label()),
                &format!(
                    "A tile of the LunaLux multiviewer on this machine ({})",
                    wall.title()
                ),
                wall.iface.as_deref(),
                &accepted,
            );
        }
        // Deliberately nothing else is reported here. A receiver that has
        // just been registered is already not receiving, and saying so
        // before the registration has reached the service is a race that
        // can only produce a fault message about a key the node does not
        // know yet.

        let stop = Arc::new(AtomicBool::new(false));
        let (patcher_tx, patcher_rx) = mpsc::channel::<Patcher>();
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
                    patch_loop(&wall, &client, &stop, &patcher, filled);
                })
                .ok()
        };
        Self {
            client,
            stop,
            patcher: patcher_tx,
            thread,
        }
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
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A controller's activations, reconciled onto the wall until the window
/// goes away.
fn patch_loop(
    wall: &Wall,
    client: &Client,
    stop: &AtomicBool,
    patcher: &Patcher,
    mut filled: Vec<Option<Tenant>>,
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
        report_tiles(wall, client, patcher, &filled);
        if !said_presence {
            let presence = client.presence();
            if presence.attached || std::time::Instant::now() >= said_by {
                lunalux_log::say!("lunalux-multiview: {}", presence.note.replace('\n', " · "));
                said_presence = true;
            }
        }

        let mut changed = false;
        for (index, tile) in wall.layout().tiles().iter().enumerate() {
            let Some(change) = client.take_change(tile.key()) else {
                continue;
            };
            match (change.receiving, change.sdp) {
                (true, Some(sdp)) => {
                    lunalux_log::say!(
                        "lunalux-multiview: tile {} ← {}",
                        tile.label(),
                        change.label
                    );
                    filled[index] = Some(Tenant {
                        spec: wall.spec_for_sdp(format!("routed to {}", tile.key()), sdp),
                        routed: true,
                    });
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
                        tile.label()
                    );
                    client.receiver_closed(tile.key());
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
                            lunalux_log::say!("lunalux-multiview: tile {} cleared", tile.label());
                            client.receiver_closed(tile.key());
                            changed = true;
                        }
                        Some(false) => lunalux_log::say!(
                            "lunalux-multiview: tile {} was deactivated over NMOS, but what is in \
                             it was put there by hand, so it stays; route a stream here to replace it",
                            tile.label()
                        ),
                        None => client.receiver_closed(tile.key()),
                    }
                }
            }
        }
        if !changed {
            continue;
        }

        match rebuild(wall, patcher.showing().as_ref(), &filled) {
            Ok((sources, composition)) => {
                if !patcher.patch(sources, composition) {
                    // The window has gone. Nothing left to patch.
                    return;
                }
            }
            Err(problem) => {
                // A stream a controller described that this machine cannot
                // actually receive. Say which, and leave the wall alone
                // rather than tearing down the tiles that are working.
                lunalux_log::say!("lunalux-multiview: cannot show that — {problem}");
            }
        }
    }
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
fn report_tiles(wall: &Wall, client: &Client, patcher: &Patcher, filled: &[Option<Tenant>]) {
    let showing = patcher.showing();
    for (tile, tenant) in wall.layout().tiles().iter().zip(filled) {
        let counters = tenant.as_ref().and_then(|tenant| {
            showing
                .streams()
                .iter()
                .find(|stream| stream.spec() == &tenant.spec)
                .map(|stream| counters(stream))
        });
        client.receiver_counters(tile.key(), counters);
    }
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
        },
        None => {
            let stats = stream.stats();
            Counters {
                payload_bytes: stats.rx.bytes,
                packets: stats.rx.packets,
                frames: stats.frames_completed + stats.frames_damaged,
                packets_lost: stats.packets_lost,
                frames_damaged: stats.frames_damaged,
            }
        }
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

/// What a controller calls this tile.
///
/// The literal middle word is M6-08's argument, carried over: a controller
/// shows every node's receivers in one flat list, and `multiview.PGM` says
/// what kind of destination it is without anyone having to know what `PGM`
/// means on this machine. The machine's own name is prefixed by the node
/// itself, so it is not repeated here.
fn label_for(label: &str) -> String {
    format!("multiview.{label}")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let spec = wall.spec_for_sdp("routed to tile-0".to_string(), "v=0\r\n".to_string());
        match spec {
            SourceSpec::Live { iface, .. } => assert_eq!(
                iface.as_deref(),
                Some("en7"),
                "a routed tile must arrive on the interface the wall's tap was opened on"
            ),
            other => panic!("a routed stream must be a live one: {other:?}"),
        }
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
        match wall.spec_for_sdp("routed".to_string(), "v=0\r\n".to_string()) {
            SourceSpec::Live { iface, .. } => assert_eq!(iface, None),
            other => panic!("a routed stream must be a live one: {other:?}"),
        }
    }
}
