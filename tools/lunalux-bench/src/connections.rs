//! The controller: what is routed where, and how to change it.
//!
//! The operator's ask, in their words (2026-08-29): *"NMOS operations like
//! patching and unpatching between registered sources and destinations."*
//! Every node discovery found, every sender and receiver on it by the name
//! its own device gives it, what each receiver is currently listening to,
//! and two actions — patch and unpatch — that need no address typed
//! anywhere.
//!
//! # Multi-node from the first render
//!
//! The list comes from [`crate::discovery::NodeDirectory`], never from
//! `device.address`. A bench with two converters and two Macs on it is the
//! case this exists for, and a controller that can only drive the one box
//! named in a settings file is a device panel wearing a controller's name.
//! **The manual receiver panel stays exactly as it was** — pasted SDPs,
//! typed channel names, Watch on this machine. This sits beside it
//! (`goals/app-family.md`: manual paths are permanent first-class
//! features).
//!
//! # Routing is one gesture, not two
//!
//! The operator, at the bench (2026-08-30): *"why do i have to click start
//! sending? shouldnt a patch event start a source sending as soon as its
//! needed?"* So a patch **enables the sender** over IS-05 before it points
//! the receiver at it, and an unpatch switches that sender off again —
//! but only if this controller was the one that started it and nothing
//! else is routed from it. That second half is the whole care in this
//! file: switching off a sender somebody else is watching, to tidy up
//! after a route this controller made, would be a controller doing harm
//! while being helpful. **Leave as found**, and say what was left on and
//! why (M6-07).
//!
//! The routes this controller made are remembered ([`Route`]) precisely
//! because that is the one fact no device can be asked for: a box can say
//! whether it is sending, never whether *we* are the reason.
//!
//! # Why this polls on its own thread
//!
//! Reading a node's routing is one request per receiver plus one transport
//! file per video sender — a dozen or so for the bench converter. Doing
//! that inside an HTTP handler would put a browser request behind a device
//! that has just been unplugged. So a worker keeps a published view up to
//! date and `/api/connections` only ever reads what it published, which is
//! the same shape `discovery.rs` and `status.rs` already use.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_nmos::discovery::DiscoveredNode;
use lunalux_nmos::{
    Activation, Destination, Essence, Explained, NmosClient, NmosError, StreamSource, TcpTransport,
};

use crate::demo::same_stream;
use crate::discovery::NodeDirectory;

/// How often the routing view is rebuilt.
///
/// Slower than the status poll on purpose: routing changes when somebody
/// changes it, and this asks every node on the network a dozen questions.
/// An action refreshes it immediately anyway ([`Connections::refresh_now`]),
/// so this cadence only has to catch changes *somebody else* made.
const POLL: Duration = Duration::from_secs(5);

/// How often every node is read while no page is watching (N-26): nobody
/// reads `/api/connections`, so nobody waits on a fresh answer, and the
/// converters — small embedded HTTP servers that began failing once three
/// engines asked them 32 things every 5 s, day and night — get a rest. A
/// page reading it brings [`POLL`] back at once ([`Connections::watched`]).
const IDLE_POLL: Duration = Duration::from_secs(30);

/// How long after a page last read `/api/connections` it still counts as
/// watching (N-26).
const WATCHED_FOR: Duration = Duration::from_secs(30);

/// A node that failed or answered slowly is not asked again for this long,
/// doubling each time to [`BACKOFF_CAP`] (N-26). The first good answer
/// resets it.
const BACKOFF_FIRST: Duration = Duration::from_secs(5);
const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// How patient one node is allowed to be. Same reasoning as discovery's
/// peek: this happens to every node in turn, so a device that has gone
/// away must cost a couple of seconds rather than five.
const NODE_TIMEOUT: Duration = Duration::from_millis(2000);

/// How long a device is given to make its own answer true after a change.
/// Ported from the manual receiver panel, which learned the number the
/// hard way: read `active` immediately after a PATCH and the box will
/// happily tell you it has not done it yet.
const SETTLE: Duration = Duration::from_millis(400);

/// One sender, as something an operator can route *from*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceView {
    /// IS-04 sender id — the page sends this back, never shows it.
    pub id: String,
    /// What the device labels it, e.g. `SDI 1`.
    pub name: String,
    /// The device's longer name for it, when it differs — `SDI 1/Audio`.
    pub also_called: Option<String>,
    /// `video`, `audio`, `ancillary`.
    pub essence: String,
    /// `1920x1080p60`, when the sender described its stream. `None` for a
    /// sender with nothing plugged into it — which is a cabling fact worth
    /// showing, not an error worth hiding.
    pub format: Option<String>,
    /// Where it is sending, when it said.
    pub destination: Option<String>,
    /// One sentence about this sender when there is something to say.
    pub note: Option<String>,
    /// What it sends, as a receiver's `caps.media_types` would list it —
    /// `video/raw`, `video/pyrowave`, `audio/L24` — read off its transport
    /// file (OBS-10). `None` when it described no stream. The page compares
    /// this with each destination's [`DestinationView::media_types`] so a
    /// compressed flow is never offered to a receiver that cannot decode it.
    pub media_type: Option<String>,
    /// Whether it says it is sending — IS-05 `master_enable` on its
    /// `active` document (N-11). `None` where the node has no connection
    /// API to ask, which is not the same as idle.
    ///
    /// This machine's own senders are read again, live, every time the
    /// page asks ([`crate::app::App::routing`]), so a generator that died
    /// a second ago already reads as idle here.
    pub sending: Option<bool>,
    /// Whether anything is coming in on its input, for a sender that is on
    /// (N-27): `Some(false)` is **on, no signal in** — IS-05 says on, and
    /// IS-04's `subscription.active` beside it says nothing goes out, which
    /// is what the bench converters say of an input with no signal.
    /// `None` while it is off, or when it cannot say.
    pub signal_in: Option<bool>,
    /// Every destination on this network receiving it, by name —
    /// `SDI 1 on BMD Unit B` (N-21). Filled in by [`credit_listeners`]
    /// from the same attribution a destination row reads. A source with
    /// anything here is never offered Turn off: the row says who is
    /// receiving instead.
    pub received_by: Vec<String>,
    /// What kind of thing it is (N-20): one of this network's LunaLux
    /// senders — a pattern row, a wall's output, an OBS output, a Viewer's
    /// — or anything else. The page reads it for where the sender is
    /// started and whether this panel may switch it. See [`classify`].
    pub kind: SourceKind,
    /// Its declared `MAXUDP`, the largest datagram it sends, when it said
    /// (ADR 0035). `None` is the standard size. Above 1460 it is a
    /// large-packet sender, offered only to receivers that said they take
    /// it.
    pub max_udp: Option<u32>,
}

/// What kind of sender a [`SourceView`] is (N-20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// A pattern row, started on the Sender tab.
    Pattern,
    /// A wall's output, turned on on the wall's page.
    Wall,
    /// OBS's output, started in OBS.
    Obs,
    /// A Viewer's.
    Viewer,
    /// A converter, or any node that is not a LunaLux engine: it owns its
    /// on/off, which this panel may switch over IS-05 (N-21).
    ThirdParty,
}

impl SourceKind {
    /// As `/api/connections` and `/api/v1/engine` say it.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Pattern => "pattern",
            SourceKind::Wall => "wall",
            SourceKind::Obs => "obs",
            SourceKind::Viewer => "viewer",
            SourceKind::ThirdParty => "third-party",
        }
    }

    /// Back from [`SourceKind::as_str`], as another engine's document says
    /// it. `None` for a word this build does not know.
    pub fn parse(text: &str) -> Option<SourceKind> {
        [
            SourceKind::Pattern,
            SourceKind::Wall,
            SourceKind::Obs,
            SourceKind::Viewer,
            SourceKind::ThirdParty,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == text)
    }

    /// The kind of a sender on this machine's own node, from the key it was
    /// registered under: `pattern:` for a row, or the namespace the node
    /// service gave the app that attached it. `None` for a key none of
    /// these wrote.
    pub fn of_key(key: &str) -> Option<SourceKind> {
        let (prefix, _) = key.split_once(':')?;
        match prefix {
            "pattern" | "lunalux-pattern" => Some(SourceKind::Pattern),
            "lunalux-multiview" => Some(SourceKind::Wall),
            "lunalux-obs" => Some(SourceKind::Obs),
            "lunalux-viewer" => Some(SourceKind::Viewer),
            _ => None,
        }
    }

    /// Whether this is one of LunaLux's own: started and stopped where it
    /// lives, never switched from Connections (N-23).
    pub fn is_lunalux(self) -> bool {
        self != SourceKind::ThirdParty
    }
}

/// One receiver, as something an operator can route *to*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationView {
    pub id: String,
    pub name: String,
    /// The device's longer name for it, when it differs.
    pub also_called: Option<String>,
    pub essence: String,
    /// Is it receiving right now?
    pub receiving: bool,
    /// The group and port it resolved, from its own `active` document.
    pub listening_to: Option<String>,
    /// The sender that is sending there, when one on this network is —
    /// matched by destination, so it is a statement about the wire rather
    /// than about what somebody meant.
    pub source: Option<String>,
    /// That same sender's *identity*: the node key and sender id the panel
    /// already uses to name a source.
    ///
    /// UI-02 had only [`Self::source`] to go on and had to decide "is this
    /// row carrying the source the operator picked?" by rebuilding
    /// `"<name> on <label>"` in JavaScript and comparing strings — a
    /// coupling to a format string in this file, and the one thing that
    /// change flagged as fragile. UI-03 is the bug it predicted: at the
    /// bench the match missed, so a row that *said* it was receiving still
    /// offered a green Patch and there was no way to unpatch from the
    /// page. These two fields make that comparison an identity check.
    pub source_node: Option<String>,
    pub source_id: Option<String>,
    pub note: Option<String>,
    /// What this receiver says it can be given — IS-04 `caps.media_types`,
    /// verbatim (OBS-10). Empty when it declared nothing, which is not
    /// judged: see [`lunalux_nmos::Receiver::accepts`].
    pub media_types: Vec<String>,
    /// Whether anything is feeding it (N-11): `Some(false)` is **no
    /// signal** — patched, and the source it is patched to says it is not
    /// sending. `None` while it is not patched, or when nobody on this
    /// network can say, which is not judged. See [`judge_signal`].
    pub signal: Option<bool>,
    /// Which end of the wire [`Self::signal`] was judged from (N-13): the
    /// receiver's own report of the frames it is getting, where it has one,
    /// or the sender's word that it is sending. `None` when not judged.
    pub signal_by: Option<SignalBy>,
    /// Why there is no signal, when the receiver knows more than "nothing
    /// is arriving" (MV-16: its stream is sending a smaller picture than
    /// its description). Operator words, from the receiver's report.
    pub signal_reason: Option<String>,
    /// Whether its receiver hears two senders on its group (N-31): their
    /// packets interleave into one stream, so the row says so in red, with
    /// [`Self::signal_reason`] naming both, frames arriving or not.
    pub two_senders: bool,
    /// Why this route is **broken**, when it is (N-12, MV-07): patched to
    /// a sender whose media type this receiver no longer lists — a wall
    /// restarted without its codec, the route kept for it (N-08). The
    /// page reads this instead of "receiving". See [`judge_broken`].
    pub broken: Option<String>,
    /// The largest datagram it says it takes — IS-04 `caps`' max_udp
    /// (ADR 0035 decision 4). `None` when it said nothing: the standard
    /// 1460, so it is not offered a large-packet sender.
    pub max_udp: Option<u32>,
}

/// Who said whether a destination has a signal (N-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalBy {
    /// The receiver itself, from the frames it reports arriving — the
    /// truth, and the only judgment that sees a network fault.
    Receiver,
    /// The sender it is patched to, from IS-05 `master_enable` — what N-11
    /// had, and what a destination with no report still gets.
    Sender,
}

impl SignalBy {
    pub fn as_str(self) -> &'static str {
        match self {
            SignalBy::Receiver => "receiver",
            SignalBy::Sender => "sender",
        }
    }
}

/// A node's device, with its resources under it — the grouping the box
/// itself uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub sources: Vec<SourceView>,
    pub destinations: Vec<DestinationView>,
}

/// One node in the controller's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeView {
    /// The name discovery knows it by — what an action sends back to say
    /// which node it meant.
    pub key: String,
    /// What the node calls itself, which is what the operator reads.
    pub label: String,
    pub endpoint: String,
    /// Whether this is this machine's own node.
    pub is_self: bool,
    pub reachable: bool,
    /// Whether anything on it can be routed *to*. False for a node that
    /// publishes no connection API — LunaLux's own, until M6-04 — and the
    /// panel says so rather than offering a button that cannot work.
    pub can_be_routed: bool,
    /// One sentence when something is wrong, or when an empty list needs
    /// explaining.
    pub note: Option<String>,
    /// The developer-facing half, for the small print under the sentence.
    pub detail: Option<String>,
    pub devices: Vec<DeviceView>,
}

/// Everything the Connections panel renders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routing {
    /// False where this build cannot browse the network at all: an empty
    /// list then means "LunaLux cannot look", not "nothing is there".
    pub supported: bool,
    /// Whether the search is running right now — the moment-by-moment
    /// twin of `supported`, straight off
    /// [`crate::discovery::Directory::running`] (R-24). An empty panel
    /// means something different depending on it.
    pub running: bool,
    pub message: Option<String>,
    /// What is wrong with *this machine's own* presence on the network,
    /// when something is — see [`crate::app::App::stale_address_note`].
    /// Filled in by the App rather than by the controller, which reads
    /// other people's nodes and not its own settings.
    pub self_note: Option<String>,
    /// Which network NMOS discovery runs on and which one carries video,
    /// when an operator has set them apart (ADR 0020 §5) — see
    /// [`crate::app::App::network_split_note`]. `None` when they are the
    /// same interface, which is the ordinary single-NIC case and needs no
    /// sentence. Never a warning: out-of-band control is one of two normal
    /// topologies, not a fault to steer an operator away from.
    pub network_note: Option<String>,
    pub nodes: Vec<NodeView>,
}

/// Whether this machine's own media interface can receive multicast right
/// now, and why not when it cannot.
///
/// ADR 0020 §5: the question that decides whether a patch can work is not
/// which network a node was *discovered* on — under out-of-band control,
/// found-on-Wi-Fi is the normal case — it is whether the interface that
/// will actually receive the stream can join the multicast group the
/// sender's transport file names. The App computes this once, live, from
/// the same settings and interface list Settings itself checks, and hands
/// it to a patch rather than the controller re-deriving it — the
/// controller reads other nodes, not this machine's own configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMedia {
    pub usable: bool,
    /// Why not, when `usable` is false — named so a refused patch can say
    /// more than "no".
    pub reason: Option<String>,
}

/// One route this controller made, and what making it cost.
///
/// Kept because a device cannot be asked the one question an unpatch has
/// to answer: *was this sender already sending before we got here?* A box
/// reports `master_enable`, never who set it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    /// The receiver end, as the panel names a node and a resource.
    to_node: String,
    receiver_id: String,
    /// The sender end.
    from_node: String,
    sender_id: String,
    /// What to call that sender in a sentence.
    sender_name: String,
    /// Whether this controller switched that sender on to make this route.
    /// **Only a sender we started may ever be stopped** — everything else
    /// was somebody's deliberate act and is left exactly as found.
    started_sender: bool,
    /// Where the sender was sending when the route was made, which is how
    /// "is anything else listening to it" gets asked of the routing view.
    destination: Option<String>,
    /// The audio receiver on the same node this route's sound was carried
    /// to, when the destination models audio separately and the source had
    /// audio to give it (NMOS-FIX-01).
    ///
    /// Held on the video route rather than left standing on its own so
    /// that **one unpatch undoes one patch**: a route made with a single
    /// gesture that came apart into a live audio leg and a dead video one
    /// would be this controller leaving a mess behind it. The audio leg is
    /// also remembered as a [`Route`] in its own right, so everything
    /// leave-as-found knows about senders applies to it unchanged.
    audio_receiver: Option<String>,
}

#[derive(Default)]
struct Shared {
    routing: Mutex<Routing>,
    stop: AtomicBool,
    /// Bumped by an action so the next tick rebuilds immediately instead of
    /// waiting out [`POLL`] with a stale answer on screen.
    wanted: AtomicBool,
    /// Every route this controller has made and not yet undone.
    routes: Mutex<Vec<Route>>,
    /// When a page last read `/api/connections` (N-26): the poll runs at
    /// [`POLL`] while one has within [`WATCHED_FOR`], at [`IDLE_POLL`]
    /// otherwise.
    page_read: Mutex<Option<std::time::Instant>>,
    /// The transport file each receiver this controller patched was last
    /// handed, by `(node, receiver)` (N-31): what a sender whose
    /// description changes is compared with, so a receiver that already
    /// holds the new one is not patched a second time.
    handed: Mutex<HashMap<(String, String), String>>,
    /// Which node keys are LunaLux engines (N-31), as the App knows them:
    /// an engine's own follower hands its senders' new descriptions on,
    /// so the patch path's recheck is for every other box only.
    engines: Mutex<Option<EngineTest>>,
}

/// Whether a node key is a LunaLux engine's.
type EngineTest = Arc<dyn Fn(&str) -> bool + Send + Sync>;

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("routes", &self.routes)
            .field("handed", &self.handed)
            .finish_non_exhaustive()
    }
}

impl Shared {
    /// Whether a page has read the view recently enough to be watching.
    fn watched(&self) -> bool {
        self.page_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < WATCHED_FOR)
    }
}

/// The live picture of what is routed where.
#[derive(Debug)]
pub struct Connections {
    shared: Arc<Shared>,
    directory: Arc<NodeDirectory>,
    thread: Option<JoinHandle<()>>,
}

impl Connections {
    /// Starts keeping the routing view up to date from `directory`.
    pub fn start(directory: Arc<NodeDirectory>) -> Connections {
        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = Arc::clone(&shared);
            let directory = Arc::clone(&directory);
            std::thread::Builder::new()
                .name("bench-connections".into())
                .spawn(move || run(&shared, &directory))
                .ok()
        };
        Connections {
            shared,
            directory,
            thread,
        }
    }

    /// The view as it stands.
    pub fn routing(&self) -> Routing {
        self.shared
            .routing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What the network calls one sender, by its IS-04 id — see
    /// [`sender_name`].
    /// The sender sending to `destination` (`group:port`), as its id and
    /// its name (TOOL-09). How a LunaLux route is told apart: its patch
    /// names no `sender_id` (IS-05 allows `null`, and ours sends it), so
    /// the group is what the receiver and its sender share.
    pub fn sender_sending_to(&self, destination: &str) -> Option<(String, String)> {
        let routing = self
            .shared
            .routing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        routing.nodes.iter().find_map(|node| {
            node.devices
                .iter()
                .flat_map(|device| &device.sources)
                .find(|source| source.destination.as_deref() == Some(destination))
                .map(|source| (source.id.clone(), called(&node.label, &source.name)))
        })
    }

    /// A receiver's name as the page shows it, `node · input` (TOOL-09:
    /// the stream an Events line about a patch is about).
    pub fn receiver_name(&self, id: &str) -> Option<String> {
        name_of_receiver(
            &self
                .shared
                .routing
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            id,
        )
    }

    pub fn sender_name(&self, id: &str) -> Option<String> {
        sender_name(
            &self
                .shared
                .routing
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            id,
        )
    }

    /// Tells the controller which nodes are LunaLux engines (N-31): a
    /// sender on one of them is followed by that engine, so a patch that
    /// switched it on does not read its description again here.
    pub fn engines_are(&self, test: impl Fn(&str) -> bool + Send + Sync + 'static) {
        *self
            .shared
            .engines
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(test));
    }

    /// Rebuilds on the next tick rather than at the next [`POLL`].
    pub fn refresh_now(&self) {
        self.shared.wanted.store(true, Ordering::Release);
    }

    /// A page read the view (N-26). The poll keeps [`POLL`]'s pace while
    /// pages keep reading it; one arriving after a quiet spell gets a pass
    /// at once rather than the up-to-30-s-old answer an idle poll left.
    pub fn watched(&self) {
        let was_watched = self.shared.watched();
        *self
            .shared
            .page_read
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(std::time::Instant::now());
        if !was_watched {
            self.refresh_now();
        }
    }

    /// Points `receiver` on `to_node` at what `sender` on `from_node` is
    /// sending, and switches it on.
    ///
    /// Nothing here is typed by an operator: both nodes came from
    /// discovery, the transport file comes from the address the sender
    /// published, and the PATCH goes to the address the receiving device
    /// published. The sentence that comes back is read from the receiver's
    /// own `active` document afterwards — never "done" without asking.
    ///
    /// `local_media` is only ever consulted when `to_node` is this
    /// machine's own node (R-26): a remote receiver's media interface is
    /// not something this controller can see, so nothing here is
    /// second-guessed on its behalf.
    ///
    /// `follow_audio` is whether a video patch carries its sound too
    /// (NMOS-FIX-01), which it does unless the operator is routing
    /// pictures only (UI-06: a video engineer's copy of the page must not
    /// move the audio engineer's routes).
    pub fn patch(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        local_media: &LocalMedia,
        follow_audio: bool,
    ) -> Result<String, String> {
        self.patch_at(
            from_node,
            sender_id,
            to_node,
            receiver_id,
            local_media,
            follow_audio,
            &Activation::Immediate,
        )
    }

    /// [`Connections::patch`], with the receiver's switch taking effect
    /// `when` — an IS-05 scheduled activation (N-12, "Patch at hh:mm:ss").
    ///
    /// The sender is started now, as for any patch: the stream has to be
    /// on the wire at the moment the receiver takes it. Only the
    /// receiver's side, and its audio leg, wait for the moment; the device
    /// carries them out itself (N-09 on LunaLux's own node).
    #[allow(clippy::too_many_arguments)]
    pub fn patch_at(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        local_media: &LocalMedia,
        follow_audio: bool,
        when: &Activation,
    ) -> Result<String, String> {
        self.patch_and_remember(
            from_node,
            sender_id,
            to_node,
            receiver_id,
            local_media,
            None,
            follow_audio,
            when,
        )
    }

    /// [`Connections::patch`] and [`Connections::repatch`]: the PATCH, and
    /// the record an unpatch will need.
    ///
    /// A re-patch never switches a sender on, so whether this controller
    /// started it is carried over from the route it replaces — otherwise
    /// an Apply would quietly turn "ours, stop it on unpatch" into "leave
    /// it running".
    #[allow(clippy::too_many_arguments)]
    fn patch_and_remember(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        local_media: &LocalMedia,
        offered: Option<&str>,
        follow_audio: bool,
        when: &Activation,
    ) -> Result<String, String> {
        let (source_node, source) = self.node(from_node)?;
        let (target_node, target) = self.node(to_node)?;
        let target_is_self = self
            .routing()
            .nodes
            .iter()
            .find(|node| node.key == to_node)
            .is_some_and(|node| node.is_self);
        let was_ours = |receiver: &str| {
            self.route_to(to_node, receiver)
                .is_some_and(|route| route.started_sender)
        };
        let followed = self.followed(from_node, sender_id, to_node, receiver_id);
        let mut patched = patch_offering(
            (&source_node, &source),
            sender_id,
            (&target_node, &target),
            receiver_id,
            target_is_self.then_some(local_media),
            offered,
            follow_audio,
            &followed,
            when,
        )?;
        if let Some(dropped) = &patched.dropped_audio {
            self.forget(to_node, dropped);
        }
        self.hand(to_node, receiver_id, &patched.sdp);
        if offered.is_some() {
            patched.started_sender |= was_ours(receiver_id);
            if let Some(audio) = &mut patched.audio {
                audio.started_sender |= was_ours(&audio.receiver_id);
            }
        }
        // The audio leg is a route in its own right — it has a sender
        // that may have been started for it — *and* is named on the video
        // route, so one unpatch takes both halves of one gesture down.
        if let Some(audio) = &patched.audio {
            self.hand(to_node, &audio.receiver_id, &audio.sdp);
            self.remember(Route {
                to_node: to_node.to_string(),
                receiver_id: audio.receiver_id.clone(),
                from_node: from_node.to_string(),
                sender_id: audio.sender_id.clone(),
                sender_name: audio.sender_name.clone(),
                started_sender: audio.started_sender,
                destination: audio.destination.clone(),
                audio_receiver: None,
            });
        }
        self.remember(Route {
            to_node: to_node.to_string(),
            receiver_id: receiver_id.to_string(),
            from_node: from_node.to_string(),
            sender_id: sender_id.to_string(),
            sender_name: patched.sender_name,
            started_sender: patched.started_sender,
            destination: patched.destination,
            audio_receiver: patched.audio.map(|audio| audio.receiver_id),
        });
        let source_is_self = self
            .routing()
            .nodes
            .iter()
            .find(|node| node.key == from_node)
            .is_some_and(|node| node.is_self);
        let source_is_engine = self
            .shared
            .engines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|test| test(from_node));
        if patched.started_sender && offered.is_none() && !source_is_self && !source_is_engine {
            let shared = Arc::clone(&self.shared);
            let directory = Arc::clone(&self.directory);
            let (from, sender, to, receiver) = (
                from_node.to_string(),
                sender_id.to_string(),
                to_node.to_string(),
                receiver_id.to_string(),
            );
            let media = target_is_self.then(|| local_media.clone());
            let _ = std::thread::Builder::new()
                .name("bench-recheck".into())
                .spawn(move || {
                    recheck_started(
                        &shared,
                        &directory,
                        (&from, &sender),
                        (&to, &receiver),
                        media.as_ref(),
                    );
                });
        }
        self.refresh_now();
        Ok(patched.message)
    }

    /// Points `receiver` at `sender` again with the transport file `sdp`,
    /// before that sender is sending it — Apply's routes-first re-patch
    /// (UI-07). The sender is never switched on here, and a receiver's
    /// audio follows from the same file, as with [`Connections::patch`] —
    /// unless the route being re-made was made without its sound (UI-06),
    /// which this controller knows because it held no audio leg.
    pub fn repatch(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        sdp: &str,
        local_media: &LocalMedia,
    ) -> Result<String, String> {
        let follow_audio = self.route_carried_audio(to_node, receiver_id);
        self.patch_and_remember(
            from_node,
            sender_id,
            to_node,
            receiver_id,
            local_media,
            Some(sdp),
            follow_audio,
            &Activation::Immediate,
        )
    }

    /// [`Connections::repatch`] for the picture alone: `receiver` is handed
    /// `sdp` and its sound is left exactly where it is (P-10).
    ///
    /// A pattern row's sound is a sender of its own, and during Apply's
    /// stop it is off the node. Following the sound from that moment would
    /// find none and unpatch the converter's audio input (N-16's rule), so
    /// the sound is followed again by [`Connections::follow_sound`] once the
    /// new one is on the wire. The route this controller holds keeps its
    /// audio leg for that; a route somebody else made stays theirs.
    pub fn repatch_picture(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        sdp: &str,
        local_media: &LocalMedia,
    ) -> Result<String, String> {
        let (source_node, source) = self.node(from_node)?;
        let (target_node, target) = self.node(to_node)?;
        let target_is_self = self
            .routing()
            .nodes
            .iter()
            .find(|node| node.key == to_node)
            .is_some_and(|node| node.is_self);
        let patched = patch_offering(
            (&source_node, &source),
            sender_id,
            (&target_node, &target),
            receiver_id,
            target_is_self.then_some(local_media),
            Some(sdp),
            false,
            &[],
            &Activation::Immediate,
        )?;
        self.hand(to_node, receiver_id, &patched.sdp);
        if let Some(mut route) = self.route_to(to_node, receiver_id) {
            route.from_node = from_node.to_string();
            route.sender_id = sender_id.to_string();
            route.sender_name = patched.sender_name;
            route.destination = patched.destination;
            self.remember(route);
        }
        self.refresh_now();
        Ok(patched.message)
    }

    /// Carries the sound of the picture routed from `sender_id` to
    /// `receiver_id` to that destination's own audio input, as a patch's
    /// audio-follows-video does, without patching the picture again
    /// (P-10).
    ///
    /// How a pattern row's Tone coming on reaches the converter with no
    /// re-patch by hand, and how Apply's routes get their sound back once
    /// the new one is on the wire. When the source has no sound any more,
    /// the input that followed it is unpatched (N-16). A route made
    /// pictures-only (UI-06) is left alone.
    ///
    /// Returns the audio input now fed, if any, and the sentence saying
    /// what happened — empty when there was nothing to say.
    pub fn follow_sound(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
    ) -> Result<(Option<String>, String), String> {
        if !self.route_carried_audio(to_node, receiver_id) {
            return Ok((None, String::new()));
        }
        let (source_node, source) = self.node(from_node)?;
        let (target_node, target) = self.node(to_node)?;
        let senders = source.senders().map_err(|e| explain(&source_node, &e))?;
        let sender = senders
            .iter()
            .find(|sender| sender.id == sender_id)
            .cloned()
            .ok_or_else(|| {
                format!("{source_node} no longer has that output — the list has moved on.")
            })?;
        let receivers = target.receivers().map_err(|e| explain(&target_node, &e))?;
        let receiver = receivers
            .iter()
            .find(|receiver| receiver.id == receiver_id)
            .cloned()
            .ok_or_else(|| {
                format!("{target_node} no longer has that input — the list has moved on.")
            })?;
        let sdp = source
            .transport_file(&sender)
            .map_err(|e| explain(&source_node, &e))?;
        let followed = self.followed(from_node, sender_id, to_node, receiver_id);
        let mut message = String::new();
        let mut dropped = None;
        let audio = follow_audio_of(
            (&source_node, &source),
            &sender,
            &senders,
            (&target_node, &target),
            &receiver,
            &receivers,
            &sdp,
            &followed,
            &mut message,
            &mut dropped,
            &Activation::Immediate,
        );
        if let Some(dropped) = &dropped {
            self.forget(to_node, dropped);
        }
        let fed = audio.map(|audio| {
            let id = audio.receiver_id.clone();
            self.hand(to_node, &id, &audio.sdp);
            self.remember(Route {
                to_node: to_node.to_string(),
                receiver_id: audio.receiver_id,
                from_node: from_node.to_string(),
                sender_id: audio.sender_id,
                sender_name: audio.sender_name,
                started_sender: audio.started_sender,
                destination: audio.destination,
                audio_receiver: None,
            });
            if let Some(mut picture) = self.route_to(to_node, receiver_id) {
                picture.audio_receiver = Some(id.clone());
                self.remember(picture);
            }
            id
        });
        self.refresh_now();
        Ok((fed, message.trim().to_string()))
    }

    /// Every receiver listening to `sender_id` on `from_node`, as
    /// `(node, receiver)`: the routes this controller made from it, and the
    /// ones the routing view credits to it (routes made before this
    /// controller started, or by another).
    pub fn listening_to(&self, from_node: &str, sender_id: &str) -> Vec<(String, String)> {
        let mut listening: Vec<(String, String)> = self
            .routes()
            .iter()
            .filter(|route| route.from_node == from_node && route.sender_id == sender_id)
            .map(|route| (route.to_node.clone(), route.receiver_id.clone()))
            .collect();
        for node in &self.routing().nodes {
            for destination in node.devices.iter().flat_map(|device| &device.destinations) {
                let pair = (node.key.clone(), destination.id.clone());
                if destination.source_node.as_deref() == Some(from_node)
                    && destination.source_id.as_deref() == Some(sender_id)
                    && !listening.contains(&pair)
                {
                    listening.push(pair);
                }
            }
        }
        listening
    }

    /// Unpatches an audio input whose sound has gone (P-10: a pattern row's
    /// Tone switched off), the way audio follows video off (N-16). Only the
    /// input moves; the picture route that carried its sound keeps the
    /// leg, so the sound follows it again when it comes back.
    pub fn drop_sound(
        &self,
        to_node: &str,
        receiver_id: &str,
        why: &str,
    ) -> Result<String, String> {
        let (node, client) = self.node(to_node)?;
        let message = unpatch_on((&node, &client), receiver_id)?;
        self.forget(to_node, receiver_id);
        self.refresh_now();
        Ok(format!("{message} {why}").trim().to_string())
    }

    /// The audio receivers on `to_node` that were carrying the sound of
    /// `sender_id` on `from_node` — the ones that followed it (N-16).
    ///
    /// Two readings, like [`Connections::still_routed_from`]: the route
    /// this controller made to `receiver_id`, which names its audio leg,
    /// and the routing view, which credits a receiver to whatever it is
    /// listening to and so also knows about routes made before this
    /// controller started.
    fn followed(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
    ) -> Vec<String> {
        let mut followed: Vec<String> = self
            .route_to(to_node, receiver_id)
            .and_then(|route| route.audio_receiver)
            .into_iter()
            .collect();
        for node in self
            .routing()
            .nodes
            .iter()
            .filter(|node| node.key == to_node)
        {
            for destination in node.devices.iter().flat_map(|device| &device.destinations) {
                if destination.essence == "audio"
                    && destination.source_node.as_deref() == Some(from_node)
                    && destination.source_id.as_deref() == Some(sender_id)
                    && !followed.contains(&destination.id)
                {
                    followed.push(destination.id.clone());
                }
            }
        }
        followed
    }

    /// Whether re-making the route to `receiver_id` should carry its sound
    /// again: yes, unless this controller made it and made it without
    /// (UI-06's pictures-only patch, which leaves no audio leg). A route
    /// somebody else made is re-made the way a patch is by default.
    pub fn route_carried_audio(&self, to_node: &str, receiver_id: &str) -> bool {
        self.route_to(to_node, receiver_id)
            .is_none_or(|route| route.audio_receiver.is_some())
    }

    /// Turns one sender on or off, and nothing else about it (N-21).
    ///
    /// The owner's case: a converter power-cycled comes back with every
    /// sender off and its addresses kept, and a stream received by its
    /// address (a saved SDP, a wall filled by hand, another vendor's
    /// receiver) never patches, so nothing else would ever switch it on.
    /// Only `master_enable` moves — see [`switch_sender`].
    ///
    /// Off is refused while anything on this network is receiving it:
    /// the destinations this view credits to it, and the receiver the
    /// sender itself names, the same two readings an unpatch takes before
    /// it stops a sender.
    pub fn switch(&self, node_key: &str, sender_id: &str, on: bool) -> Result<String, String> {
        let (label, client) = self.node(node_key)?;
        let receiving = if on {
            Vec::new()
        } else {
            self.receiving_from(node_key, sender_id, &client)
        };
        let outcome = switch_sender((&label, &client), sender_id, on, &receiving);
        self.refresh_now();
        outcome
    }

    /// Turns on every sender of one device that is off — the device
    /// heading's Turn all on (N-21). See [`switch_device_on`].
    pub fn switch_all_on(&self, node_key: &str, device_id: &str) -> Result<String, String> {
        let (label, client) = self.node(node_key)?;
        let device = self
            .routing()
            .nodes
            .iter()
            .filter(|node| node.key == node_key)
            .flat_map(|node| &node.devices)
            .find(|device| device.id == device_id)
            .map_or_else(|| label.clone(), |device| device.name.clone());
        let outcome = switch_device_on((&label, &client), device_id, &device);
        self.refresh_now();
        outcome
    }

    /// Everything receiving `sender_id` on `node_key`, by name: what the
    /// view credits to it, and the receiver the sender's own `active`
    /// document names (a unicast route, which no group reveals).
    fn receiving_from(
        &self,
        node_key: &str,
        sender_id: &str,
        client: &NmosClient<TcpTransport>,
    ) -> Vec<String> {
        let routing = self.routing();
        let mut receiving: Vec<String> = routing
            .nodes
            .iter()
            .filter(|node| node.key == node_key)
            .flat_map(|node| node.devices.iter().flat_map(|d| &d.sources))
            .find(|source| source.id == sender_id)
            .map(|source| source.received_by.clone())
            .unwrap_or_default();
        let named = client
            .senders()
            .ok()
            .and_then(|senders| senders.into_iter().find(|s| s.id == sender_id))
            .and_then(|sender| client.active(&sender).ok())
            .and_then(|state| state.receiver_id);
        if let Some(id) = named {
            let name = name_of_receiver(&routing, &id)
                .unwrap_or_else(|| "a receiver this controller cannot see".to_string());
            if !receiving.contains(&name) {
                receiving.push(name);
            }
        }
        receiving
    }

    /// Switches a receiver off, and the sender that was feeding it when
    /// this controller is the reason that sender is on and nothing else is
    /// routed from it. Every step confirmed the same way a patch is.
    pub fn unpatch(&self, node_key: &str, receiver_id: &str) -> Result<String, String> {
        let (node, client) = self.node(node_key)?;
        // Whatever this route carried its sound to comes down with it: one
        // gesture made both, so one gesture undoes both (NMOS-FIX-01).
        // Read before anything is switched off, for the same reason the
        // route itself is.
        let audio_receiver = self
            .route_to(node_key, receiver_id)
            .and_then(|route| route.audio_receiver);
        let mut message = self.unpatch_one(node_key, (&node, &client), receiver_id)?;
        if let Some(audio_receiver) = audio_receiver {
            match self.unpatch_one(node_key, (&node, &client), &audio_receiver) {
                Ok(audio) => {
                    message.push(' ');
                    message.push_str(&audio);
                }
                // The picture is down and the sound is not: worth a
                // sentence, never worth failing an unpatch that did what
                // it was asked.
                Err(e) => {
                    message.push_str(&format!(" Its audio could not be switched off too: {e}"));
                }
            }
        }
        self.refresh_now();
        Ok(message)
    }

    /// One receiver switched off, and the sender behind it settled.
    ///
    /// Read the route before the receiver is switched off, and only
    /// *forget* it once it has been: afterwards the box no longer says
    /// what it was listening to, but an unpatch that failed has changed
    /// nothing and must leave the operator able to try again.
    fn unpatch_one(
        &self,
        node_key: &str,
        target: Talking<'_>,
        receiver_id: &str,
    ) -> Result<String, String> {
        let route = self.route_to(node_key, receiver_id);
        let mut message = unpatch_on(target, receiver_id)?;
        self.handed()
            .remove(&(node_key.to_string(), receiver_id.to_string()));
        if let Some(route) = route {
            self.forget(node_key, receiver_id);
            message.push(' ');
            message.push_str(&self.settle_sender(&route));
        }
        Ok(message)
    }

    /// What to do about the sender an unpatched route was coming from, and
    /// the sentence saying what was done.
    ///
    /// The three answers, in the order they are ruled out: a sender this
    /// controller did not start is never touched; a sender something else
    /// is still routed from is never touched; only what is left gets
    /// switched off. Each says which of the three it was, because "your
    /// stream is still running" and "your stream has been stopped" are
    /// facts an operator has to be able to read off the screen rather than
    /// off the box.
    fn settle_sender(&self, route: &Route) -> String {
        if !route.started_sender {
            let name = self.label_of(&route.from_node);
            return left_as_found(route, &name);
        }
        let Ok((source_node, source)) = self.node(&route.from_node) else {
            return format!(
                "{} is left sending: {} is no longer on the network to be told otherwise.",
                called(&route.from_node, &route.sender_name),
                route.from_node
            );
        };
        let still = self.still_routed_from(route, &source);
        settle_sender_with((&source_node, &source), route, &still)
    }

    /// Everything still listening to what this route's sender is sending,
    /// by name, ignoring the receiver this unpatch has just switched off.
    ///
    /// Two independent readings, because neither is sufficient on its own:
    /// the routing view knows about every receiver on the network but is
    /// as old as the last poll, and the sender's own `receiver_id` is
    /// current but is null for every multicast route ever made — a group
    /// is not a subscription. A sender is only switched off when both say
    /// nothing is there.
    fn still_routed_from(&self, route: &Route, source: &NmosClient<TcpTransport>) -> Vec<String> {
        let mut still = match &route.destination {
            Some(destination) => other_routes_to(
                &self.routing(),
                destination,
                (&route.to_node, &route.receiver_id),
            ),
            None => Vec::new(),
        };
        let named = source
            .senders()
            .ok()
            .and_then(|senders| senders.into_iter().find(|s| s.id == route.sender_id))
            .and_then(|sender| source.active(&sender).ok())
            .and_then(|state| state.receiver_id)
            .filter(|id| *id != route.receiver_id);
        if let Some(id) = named {
            let name = name_of_receiver(&self.routing(), &id)
                .unwrap_or_else(|| "a receiver this controller cannot see".to_string());
            if !still.contains(&name) {
                still.push(name);
            }
        }
        still
    }

    /// Records a route this controller made, replacing whatever it had
    /// recorded about that receiver.
    fn remember(&self, route: Route) {
        let mut routes = self.routes();
        routes
            .retain(|held| held.to_node != route.to_node || held.receiver_id != route.receiver_id);
        routes.push(route);
    }

    /// What this controller recorded about a receiver, if it made the
    /// route that filled it.
    fn route_to(&self, node_key: &str, receiver_id: &str) -> Option<Route> {
        self.routes()
            .iter()
            .find(|held| held.to_node == node_key && held.receiver_id == receiver_id)
            .cloned()
    }

    /// Takes that record back.
    fn forget(&self, node_key: &str, receiver_id: &str) {
        self.routes()
            .retain(|held| held.to_node != node_key || held.receiver_id != receiver_id);
    }

    /// Records that `receiver_id` on `to_node` was handed `sdp` (N-31).
    fn hand(&self, to_node: &str, receiver_id: &str, sdp: &str) {
        self.handed().insert(
            (to_node.to_string(), receiver_id.to_string()),
            sdp.to_string(),
        );
    }

    /// Whether `receiver_id` on `to_node` was last handed, by this
    /// controller, a file describing the same stream as `sdp` (N-31) — the
    /// `o=` line aside, which no receiver fits itself to.
    pub fn holds(&self, to_node: &str, receiver_id: &str, sdp: &str) -> bool {
        self.handed()
            .get(&(to_node.to_string(), receiver_id.to_string()))
            .is_some_and(|held| same_stream(held, sdp))
    }

    fn handed(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), String>> {
        self.shared
            .handed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn routes(&self) -> std::sync::MutexGuard<'_, Vec<Route>> {
        self.shared
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// What the panel calls a node, for a sentence that needs no client.
    fn label_of(&self, key: &str) -> String {
        self.routing()
            .nodes
            .iter()
            .find(|node| node.key == key)
            .map(|node| node.label.clone())
            .unwrap_or_else(|| key.to_string())
    }

    /// The client for a node the panel named, and the label to blame in a
    /// sentence. A node that has gone off the network between the page
    /// rendering and the button being pressed is the ordinary case here,
    /// so it gets a sentence rather than a lookup failure.
    fn node(&self, key: &str) -> Result<(String, NmosClient<TcpTransport>), String> {
        node_of(&self.shared, &self.directory, key)
    }
}

/// [`Connections::node`], for a thread that holds the controller's parts
/// rather than the controller.
fn node_of(
    shared: &Shared,
    directory: &NodeDirectory,
    key: &str,
) -> Result<(String, NmosClient<TcpTransport>), String> {
    let label = shared
        .routing
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .nodes
        .iter()
        .find(|node| node.key == key)
        .map(|node| node.label.clone())
        .unwrap_or_else(|| key.to_string());
    let node = directory.node(key).ok_or_else(|| {
        format!(
            "{label} is no longer on the network. Check that it is powered on, then try \
             again."
        )
    })?;
    let client = node
        .client()
        .map_err(|e| format!("{} {}", e, e.what_to_do()))?
        .called(&label);
    Ok((label, client))
}

/// How long after a patch that switched its sender on that sender's
/// transport file is read again (N-31).
const RECHECK_AFTER: Duration = Duration::from_secs(1);

/// The patch path's half of a route following its sender (N-31): a sender
/// this controller switched on to make a route may describe its stream
/// differently once it is on — a converter's file read [`SETTLE`] after the
/// switch is the one it kept while off. [`RECHECK_AFTER`] later the file is
/// read again, and the receiver is handed it if it describes another
/// stream. A sender on this machine's own node is the follower's
/// ([`crate::follow`]); this is for every other box.
fn recheck_started(
    shared: &Arc<Shared>,
    directory: &NodeDirectory,
    (from_node, sender_id): (&str, &str),
    (to_node, receiver_id): (&str, &str),
    target_media: Option<&LocalMedia>,
) {
    std::thread::sleep(RECHECK_AFTER);
    let key = (to_node.to_string(), receiver_id.to_string());
    let held = || {
        shared
            .handed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
    };
    // Unpatched meanwhile: nothing to follow.
    let Some(given) = held() else {
        return;
    };
    let Ok((source_node, source)) = node_of(shared, directory, from_node) else {
        return;
    };
    let Some(sender) = source
        .senders()
        .ok()
        .and_then(|senders| senders.into_iter().find(|sender| sender.id == sender_id))
    else {
        return;
    };
    let Ok(now) = source.transport_file(&sender) else {
        return;
    };
    if same_stream(&given, &now) {
        return;
    }
    let Ok((target_node, target)) = node_of(shared, directory, to_node) else {
        return;
    };
    let name = listing_name(&sender.label, &sender.description).0;
    match patch_offering(
        (&source_node, &source),
        sender_id,
        (&target_node, &target),
        receiver_id,
        target_media,
        Some(&now),
        false,
        &[],
        &Activation::Immediate,
    ) {
        Ok(patched) => {
            shared
                .handed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, patched.sdp);
            lunalux_log::say!(
                "connections: {name} on {source_node} described its stream differently once it \
                 was on, so the receiver was handed the new description. {}",
                patched.message
            );
        }
        Err(problem) => lunalux_log::say!(
            "connections: {name} on {source_node} described its stream differently once it was \
             on, and the receiver could not be handed the new description: {problem}"
        ),
    }
    shared.wanted.store(true, Ordering::Release);
}

impl Drop for Connections {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A node the controller is talking to: what to call it in a sentence, and
/// how to reach it.
type Talking<'a> = (&'a str, &'a NmosClient<TcpTransport>);

/// A patch that went through, and everything undoing it will need to know.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Patched {
    message: String,
    /// What to call the sender in a sentence.
    sender_name: String,
    /// Whether this controller switched the sender on to make the route.
    started_sender: bool,
    /// Where the sender is sending, as its transport file says.
    destination: Option<String>,
    /// The audio that followed the video, when any did.
    audio: Option<AudioLeg>,
    /// The audio receiver that had been following this source and was
    /// unpatched because the source no longer carries sound (N-16).
    dropped_audio: Option<String>,
    /// The transport file the receiver was handed (N-31).
    sdp: String,
}

/// The second half of one patch: the sound, on the destination's own audio
/// receiver.
///
/// Its own record rather than a flag on [`Patched`] because it is a route
/// in every sense an unpatch cares about — it has a sender that may have
/// been started for it, and a group somebody else may be listening to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioLeg {
    /// The audio receiver on the destination node.
    receiver_id: String,
    /// The sender it was fed from. The same sender as the video when the
    /// source publishes one transport file carrying both essences, which
    /// is what LunaLux's own senders do.
    sender_id: String,
    sender_name: String,
    started_sender: bool,
    destination: Option<String>,
    /// The transport file the audio receiver was handed (N-31).
    sdp: String,
}

/// Points `receiver_id` on one node at what `sender_id` on another is
/// sending, starting that sender if it is not already sending, and
/// switches the receiver on.
///
/// Split out from [`Connections::patch`] so it can be driven by two
/// clients directly: the cross-node case is the one the sprint exists for
/// and it must be testable without a network to browse. Everything that
/// makes it *the controller* — that both nodes came from discovery, that
/// the transport file comes from the address the sender published, that
/// the PATCH goes to the address the receiving device published — is here.
#[cfg(test)]
fn patch_between(
    source: Talking<'_>,
    sender_id: &str,
    target: Talking<'_>,
    receiver_id: &str,
    target_media: Option<&LocalMedia>,
) -> Result<Patched, String> {
    patch_offering(
        source,
        sender_id,
        target,
        receiver_id,
        target_media,
        None,
        true,
        &[],
        &Activation::Immediate,
    )
}

/// [`patch_between`], or — with `offered` — a patch with *that* transport
/// file rather than the one the sender publishes, and with the sender left
/// exactly as it is (UI-07).
///
/// The second is how Apply puts its routes first: the new file exists
/// before the new stream does (`lunalux-pattern --sdp-only`), every
/// receiver is handed it while nothing is sending, and only then does the
/// stream start. Switching the sender on here would start the row a second
/// time behind Apply's back, so an offered patch never does.
///
/// `follow_audio: false` patches the picture alone (UI-06). `followed` is
/// what [`follow_audio_of`] takes: the destination's audio receivers that
/// were carrying this source's sound before.
#[allow(clippy::too_many_arguments)]
fn patch_offering(
    source: Talking<'_>,
    sender_id: &str,
    target: Talking<'_>,
    receiver_id: &str,
    target_media: Option<&LocalMedia>,
    offered: Option<&str>,
    follow_audio: bool,
    followed: &[String],
    when: &Activation,
) -> Result<Patched, String> {
    let (source_node, source_client) = source;
    let (target_node, target_client) = target;

    let senders = source_client
        .senders()
        .map_err(|e| explain(source_node, &e))?;
    let sender = senders
        .iter()
        .find(|sender| sender.id == sender_id)
        .cloned()
        .ok_or_else(|| {
            format!("{source_node} no longer has that output — the list has moved on.")
        })?;
    let receivers = target_client
        .receivers()
        .map_err(|e| explain(target_node, &e))?;
    let receiver = receivers
        .iter()
        .find(|receiver| receiver.id == receiver_id)
        .cloned()
        .ok_or_else(|| {
            format!("{target_node} no longer has that input — the list has moved on.")
        })?;

    let sender_name = listing_name(&sender.label, &sender.description).0;
    let from = called(source_node, &sender_name);

    // OBS-10: a stream the receiver says it cannot decode is refused before
    // anything is switched on — a converter handed a PyroWave flow shows
    // black, and starting a sender for that route would be a change with
    // nothing to show for it. A sender that describes nothing while it is
    // off is checked again once its transport file exists, below.
    let sent = match offered {
        // Checked below, against the file that will actually be sent.
        Some(_) => None,
        None => source_client.sent_stream(&sender).ok(),
    };
    if let Some(stream) = sent {
        cannot_decode(
            &receiver,
            &stream.media_type(),
            &sender_name,
            source_node,
            target_node,
        )?;
        // ADR 0035 decision 5: nor large packets to a receiver that has not
        // said it takes them — a converter drops every one.
        if let lunalux_nmos::SentStream::Video(video) = &stream {
            too_large(
                &receiver,
                video.max_udp,
                &sender_name,
                source_node,
                target_node,
            )?;
        }
    }

    // **Routing starts the source** (M6-07). A sender that is switched off
    // used to be refused here — "start it, then patch it" — which is the
    // second click the owner asked why they had to make. It is switched on
    // instead, over IS-05, on the box's own connection API. A node with no
    // connection API cannot be asked or told and is not held to this: it
    // has a transport file or it has nothing, and the next step finds out
    // which.
    let mut started_sender = false;
    let current = match offered {
        Some(_) => None,
        None => source_client.active(&sender).ok(),
    };
    if let Some(state) = current {
        if !state.transmitting {
            source_client
                .set_transmitting(&sender, true)
                .map_err(|e| format!("{from} could not be started: {}", Explained(&e)))?;
            // The device needs a moment before its own answer — and its
            // transport file — is true.
            std::thread::sleep(SETTLE);
            started_sender = true;
        }
    }

    // Leave as found: everything from here can fail, and a sender this
    // controller switched on for a route that never happened is a change
    // nobody asked for.
    let undo = |message: String| {
        if started_sender {
            let _ = source_client.set_transmitting(&sender, false);
            return format!("{message} {from} was left as it was found.");
        }
        message
    };

    let fetched = match offered {
        Some(sdp) => Ok(sdp.to_string()),
        None => source_client.transport_file(&sender),
    };
    let sdp = match fetched {
        Ok(sdp) => sdp,
        // With this hardware a sender that will not describe its stream is
        // an input with nothing plugged into it. Say *that* — an operator
        // can act on a cable, not on "is not describing a video stream".
        Err(e @ NmosError::NoTransportFile { .. }) => {
            return Err(undo(format!(
                "{from} has no video on its input, so there is nothing \
                 to route from it. {}",
                e.what_to_do()
            )))
        }
        Err(e) => return Err(undo(explain(source_node, &e))),
    };
    let parsed_format = lunalux_sdp::parse(&sdp)
        .ok()
        .and_then(|parsed| lunalux_nmos::StreamFormat::from_sdp(&sdp, &parsed.description));
    if let Some(format) = &parsed_format {
        cannot_decode(
            &receiver,
            &format.media_type(),
            &sender_name,
            source_node,
            target_node,
        )
        .map_err(undo)?;
        too_large(
            &receiver,
            format.max_udp,
            &sender_name,
            source_node,
            target_node,
        )
        .map_err(undo)?;
    }
    let parsed_destination = parsed_format.and_then(|format| format.destination);

    // R-26, ADR 0020 §5: the transport file just fetched carries the
    // answer to the question that actually decides whether this patch can
    // work — not which network the sender was *discovered* on, which is
    // never the test (found-on-Wi-Fi is the normal shape under out-of-band
    // control), but whether this machine's own media interface can
    // receive the multicast group named there. Checked only when the
    // receiver being patched is this machine's own — a remote node's
    // media interface is not something this controller can see, so
    // nothing here is second-guessed on its behalf — and only for
    // multicast: a unicast transport is a narrower question this does not
    // chase (the module docs of `lunalux-net`'s subnet check make the
    // same call). Refused *before* the PATCH is sent, with a reason,
    // rather than sent and left to fail silently once video never shows
    // up.
    if let Some(media) = target_media.filter(|media| !media.usable) {
        let group_is_multicast = parsed_destination
            .as_ref()
            .and_then(|d| d.ip.parse::<std::net::Ipv4Addr>().ok())
            .is_some_and(|ip| ip.is_multicast());
        if group_is_multicast {
            let reason = media
                .reason
                .as_deref()
                .unwrap_or("its media interface cannot receive multicast right now");
            return Err(undo(format!(
                "{from} sends to a multicast group this machine cannot \
                 receive: {reason}. Fix the media interface in Settings, then patch again."
            )));
        }
    }

    let destination = parsed_destination.map(|destination| destination.to_string());

    if let Err(e) = target_client.patch_receiver_at(&receiver, StreamSource::Sdp(&sdp), true, when)
    {
        return Err(undo(explain(target_node, &e)));
    }

    let receiver_name = listing_name(&receiver.label, &receiver.description).0;
    let what = format!("{from} to {}", called(target_node, &receiver_name));
    let started = if started_sender {
        format!("Started {from}. ")
    } else {
        String::new()
    };
    let scheduled = *when != Activation::Immediate;
    if !scheduled {
        // The device needs a moment before its own answer is true.
        std::thread::sleep(SETTLE);
    }
    let mut message = if scheduled {
        // Nothing to confirm yet: the box carries it out at the moment.
        format!("{started}Scheduled {what}. The box switches at the time given.")
    } else {
        match target_client.receiver_active(&receiver) {
            Ok(state) if state.enabled => match state.listening_to {
                Some(destination) => {
                    format!("{started}Patched {what}. It is receiving {destination}.")
                }
                None => format!(
                "{started}Patched {what}, but {target_node} has not settled on a stream for it \
                 yet — look at the box itself."
            ),
            },
            Ok(_) => format!(
            "{started}Patched {what}, but {target_node} says it is not receiving — look at the \
             box itself."
        ),
            Err(e) => format!(
                "{started}Patched {what}, but that could not be confirmed: {}",
                Explained(&e)
            ),
        }
    };

    // Audio follows video (NMOS-FIX-01). Deliberately *after* the picture
    // is through and deliberately unable to fail it: the operator asked
    // for a route and has one, and a box that will not take the sound is
    // a sentence to read rather than a patch to roll back. Not at all
    // when the operator is routing pictures only (UI-06).
    let mut dropped_audio = None;
    let audio = if follow_audio {
        follow_audio_of(
            (source_node, source_client),
            &sender,
            &senders,
            (target_node, target_client),
            &receiver,
            &receivers,
            &sdp,
            followed,
            &mut message,
            &mut dropped_audio,
            when,
        )
    } else {
        None
    };

    Ok(Patched {
        message,
        sender_name,
        started_sender,
        destination,
        audio,
        dropped_audio,
        sdp,
    })
}

/// Carries the sound of a video patch to the destination's own audio
/// receiver, and says in `message` what happened either way.
///
/// **Why automatic rather than a second button** (the brief's open
/// question): an operator patching a source to a converter means the
/// programme, and a picture that arrives without its sound is the failure
/// this exists to fix, not a state anybody asked for. It is also the only
/// answer that costs no new control — audio senders and audio receivers
/// are already rows on the Connections page, so routing the two essences
/// *apart* stays exactly as available as routing them together
/// (`goals/app-family.md`: manual paths are permanent first-class
/// features). Nothing here fires unless the destination models audio
/// separately, so a LunaLux viewer — one receiver, both essences in one
/// transport file — is untouched.
///
/// `followed` names the audio receivers on the destination that were
/// carrying this source's sound before this patch. When the source has
/// none any more, the one of those this would have fed is unpatched and
/// named in `dropped` (N-16).
#[allow(clippy::too_many_arguments)]
fn follow_audio_of(
    source: Talking<'_>,
    sender: &lunalux_nmos::Sender,
    senders: &[lunalux_nmos::Sender],
    target: Talking<'_>,
    receiver: &lunalux_nmos::Receiver,
    receivers: &[lunalux_nmos::Receiver],
    sdp: &str,
    followed: &[String],
    message: &mut String,
    dropped: &mut Option<String>,
    when: &Activation,
) -> Option<AudioLeg> {
    let scheduled = *when != Activation::Immediate;
    let (source_node, source_client) = source;
    let (target_node, target_client) = target;

    // An explicit audio patch is already the thing this would do, and a
    // patch onto an ancillary receiver is not a programme feed.
    if receiver.essence != Essence::Video {
        return None;
    }
    // Nothing to carry sound to. The Mac-to-Mac case, and the one this
    // must leave exactly as it was.
    let audio_in = companion(receivers, receiver, Essence::Audio)?;
    let audio_name = listing_name(&audio_in.label, &audio_in.description).0;
    let audio_to = called(target_node, &audio_name);

    let audio_out = match sound_of(senders, sender, sdp, |other| {
        source_client.transport_file(other).ok()
    }) {
        Some(audio_out) => audio_out,
        None if followed.contains(&audio_in.id) => {
            // Audio follows video off, too (N-16, UI-07's Apply): this input
            // was carrying this source's sound, and the source no longer
            // has any. Left patched, it would sit on a silent group looking
            // routed. The sender is not touched — it still feeds the
            // picture. A scheduled patch drops it at the same moment.
            if scheduled {
                match target_client.disconnect_receiver_at(audio_in, when) {
                    Ok(()) => {
                        message.push_str(&format!(
                            " {source_node} sends no sound on that output, so {audio_to} is unpatched at the same moment."
                        ));
                        *dropped = Some(audio_in.id.clone());
                    }
                    Err(e) => message.push_str(&format!(
                        " {source_node} sends no sound on that output, but {audio_to} could not be scheduled to unpatch: {}",
                        Explained(&e)
                    )),
                }
                return None;
            }
            match unpatch_on((target_node, target_client), &audio_in.id) {
                Ok(_) => {
                    message.push_str(&format!(
                        " {source_node} no longer sends sound on that output, so {audio_to} was unpatched rather than left listening to a silent \
                         group."
                    ));
                    *dropped = Some(audio_in.id.clone());
                }
                Err(e) => message.push_str(&format!(
                    " {source_node} no longer sends sound on that output, but {audio_to} could not be unpatched: {e}"
                )),
            }
            return None;
        }
        None => {
            message.push_str(&format!(
                " {audio_to} was left alone: {source_node} has no audio on \
                 that output to send it."
            ));
            return None;
        }
    };
    let audio_name_out = listing_name(&audio_out.label, &audio_out.description).0;
    let audio_from = called(source_node, &audio_name_out);

    // The same one-gesture rule the picture gets (M6-07): a sender that
    // has to be on for this route is switched on, and remembered as ours
    // so an unpatch may switch it off again.
    let mut started_sender = false;
    if audio_out.id != sender.id {
        if let Ok(state) = source_client.active(audio_out) {
            if !state.transmitting {
                if let Err(e) = source_client.set_transmitting(audio_out, true) {
                    message.push_str(&format!(
                        " {audio_from} could not be started, so \
                         {audio_to} has no sound: {}",
                        Explained(&e)
                    ));
                    return None;
                }
                std::thread::sleep(SETTLE);
                started_sender = true;
            }
        }
    }
    let undo = |message: &mut String| {
        if started_sender {
            let _ = source_client.set_transmitting(audio_out, false);
            message.push_str(&format!(" {audio_from} was left as it was found."));
        }
    };

    // The audio sender's own transport file, or the one already in hand
    // when both essences share it.
    let audio_sdp = if audio_out.id == sender.id {
        sdp.to_string()
    } else {
        match source_client.transport_file(audio_out) {
            Ok(text) => text,
            Err(e) => {
                message.push_str(&format!(
                    " {audio_to} has no sound: {audio_from} would not describe its stream — {}",
                    Explained(&e)
                ));
                undo(message);
                return None;
            }
        }
    };
    let destination = lunalux_sdp::parse(&audio_sdp)
        .ok()
        .and_then(|parsed| lunalux_nmos::AudioStream::from_sdp(&audio_sdp, &parsed.description))
        .and_then(|audio| audio.destination)
        .map(|destination| destination.to_string());

    if let Err(e) =
        target_client.patch_receiver_at(audio_in, StreamSource::Sdp(&audio_sdp), true, when)
    {
        message.push_str(&format!(
            " The picture is through, but {audio_to} refused the sound: {}",
            Explained(&e)
        ));
        undo(message);
        return None;
    }
    if scheduled {
        message.push_str(&format!(
            " Its audio follows to {audio_to} at the same moment."
        ));
        return Some(AudioLeg {
            receiver_id: audio_in.id.clone(),
            sender_id: audio_out.id.clone(),
            sender_name: audio_name_out,
            started_sender,
            destination,
            sdp: audio_sdp,
        });
    }
    std::thread::sleep(SETTLE);
    message.push_str(&match target_client.receiver_active(audio_in) {
        Ok(state) if state.enabled => match state.listening_to {
            Some(group) => format!(
                " Its audio followed to {audio_to}, \
                                    receiving {group}."
            ),
            None => format!(
                " Its audio followed to {audio_to}, but {target_node} has \
                 not settled on a stream for it yet — look at the box itself."
            ),
        },
        Ok(_) => format!(
            " Its audio was sent to {audio_to}, but {target_node} says that \
             input is not receiving — look at the box itself."
        ),
        Err(e) => format!(
            " Its audio was sent to {audio_to}, but that could not be \
             confirmed: {}",
            Explained(&e)
        ),
    });
    Some(AudioLeg {
        receiver_id: audio_in.id.clone(),
        sender_id: audio_out.id.clone(),
        sender_name: audio_name_out,
        started_sender,
        destination,
        sdp: audio_sdp,
    })
}

/// The sender whose sound goes with the picture `sender` sends as `sdp`:
/// its own audio sender when it has one, `sender` itself when its own
/// transport file carries the sound, `None` when it has none.
///
/// A spec 2110 device routes essences independently and has the first;
/// LunaLux's patterns publish the second. The pair is found by what the
/// source says before what it is called (N-16): the device's grouping,
/// then the session its transport files share — the OBS output's only word
/// on the matter — and only then the names. The session is not asked of a
/// picture whose own file carries sound: that file is already the answer.
///
/// `fetch` reads another sender's transport file; see [`in_same_session`].
fn sound_of<'a>(
    senders: &'a [lunalux_nmos::Sender],
    sender: &'a lunalux_nmos::Sender,
    sdp: &str,
    fetch: impl Fn(&lunalux_nmos::Sender) -> Option<String>,
) -> Option<&'a lunalux_nmos::Sender> {
    let carries_audio = lunalux_sdp::parse(sdp).ok().is_some_and(|parsed| {
        lunalux_nmos::AudioStream::from_sdp(sdp, &parsed.description).is_some()
    });
    grouped(senders, sender, Essence::Audio)
        .or_else(|| {
            (!carries_audio)
                .then(|| in_same_session(senders, sender, sdp, fetch))
                .flatten()
        })
        .or_else(|| named_or_alone(senders, sender, Essence::Audio))
        .or_else(|| carries_audio.then_some(sender))
}

/// One resource of a device, as the search for "the audio that goes with
/// this video" reads it.
///
/// A trait rather than two near-identical searches because the question is
/// the same on both sides of a patch: the converter names its inputs and
/// outputs alike, groups them alike, and hangs them off the same
/// per-channel device.
trait Channel {
    fn essence(&self) -> Essence;
    fn group(&self) -> Option<&lunalux_nmos::GroupHint>;
    fn device_id(&self) -> &str;
    /// The channel's name with any essence suffix taken off: `SDI 1/Audio`
    /// and `SDI 1` are both `sdi 1`.
    fn stem(&self) -> String;
}

fn stem_of(description: &str, label: &str) -> String {
    let name = if description.trim().is_empty() {
        label
    } else {
        description
    };
    name.split('/')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

impl Channel for lunalux_nmos::Sender {
    fn essence(&self) -> Essence {
        self.essence
    }
    fn group(&self) -> Option<&lunalux_nmos::GroupHint> {
        self.group.as_ref()
    }
    fn device_id(&self) -> &str {
        &self.device_id
    }
    fn stem(&self) -> String {
        stem_of(&self.description, &self.label)
    }
}

impl Channel for lunalux_nmos::Receiver {
    fn essence(&self) -> Essence {
        self.essence
    }
    fn group(&self) -> Option<&lunalux_nmos::GroupHint> {
        self.group.as_ref()
    }
    fn device_id(&self) -> &str {
        &self.device_id
    }
    fn stem(&self) -> String {
        stem_of(&self.description, &self.label)
    }
}

/// The resource carrying `want` for the same physical channel as `anchor`.
///
/// Three readings, most authoritative first, and the search stops at the
/// first that answers:
///
/// 1. **The device's own grouping** — BCP-002-01's `grouphint` tag, which
///    exists to answer exactly this and which the bench converter sets on
///    every resource (`Receive0:Video`, `Receive0:Audio`).
/// 2. **The same device and the same channel name**, for a device that
///    tags nothing but names its essences `SDI 1` and `SDI 1/Audio`.
/// 3. **The same device, when that device is one channel and nothing
///    else.** Exactly one resource of the essence being looked for *and*
///    exactly one of the anchor's own, which is how this converter models
///    itself — three devices for three SDI channels, one video and one
///    audio each — and leaves no room to get it wrong.
///
/// Ambiguity answers `None` rather than guessing, and rule 3's second
/// half is why. LunaLux's own node hangs **every** sender off one device:
/// two pattern rows, an OBS output, whatever else this machine is
/// running. "One audio resource on the device" is true there and means
/// nothing — it would have carried OBS's programme sound to a converter
/// behind a pattern row's picture, which is worse than carrying none. A
/// device with several pictures on it is not a channel, so it is not
/// answered for.
fn companion<'a, T: Channel>(all: &'a [T], anchor: &T, want: Essence) -> Option<&'a T> {
    grouped(all, anchor, want).or_else(|| named_or_alone(all, anchor, want))
}

/// [`companion`]'s first reading on its own: the device's `grouphint`.
fn grouped<'a, T: Channel>(all: &'a [T], anchor: &T, want: Essence) -> Option<&'a T> {
    let group = anchor.group()?;
    all.iter().find(|other| {
        other.essence() == want && other.group().is_some_and(|g| g.group == group.group)
    })
}

/// [`companion`]'s second and third readings: the channel's name, then a
/// device that is one channel and nothing else.
fn named_or_alone<'a, T: Channel>(all: &'a [T], anchor: &T, want: Essence) -> Option<&'a T> {
    let stem = anchor.stem();
    if let Some(found) = all.iter().find(|other| {
        other.essence() == want && other.device_id() == anchor.device_id() && other.stem() == stem
    }) {
        return Some(found);
    }
    let on_device = |essence: Essence| {
        all.iter()
            .filter(move |other| {
                other.essence() == essence && other.device_id() == anchor.device_id()
            })
            .collect::<Vec<_>>()
    };
    if on_device(anchor.essence()).len() != 1 {
        return None;
    }
    match on_device(want).as_slice() {
        [only] => Some(only),
        _ => None,
    }
}

/// The audio sender on `anchor`'s device whose transport file describes the
/// same SDP session as `anchor_sdp` (N-16).
///
/// This is what the OBS output says about its pair, and it says nothing
/// else: its two senders are labelled `<name> — video` and `<name> — audio`,
/// described by two different sentences, untagged, and hang off the one
/// device every sender on that machine shares — so neither the grouping nor
/// the name readings of [`companion`] could answer, and the bench day of
/// 2026-09-27 had to patch its sound by hand. But both transport files are
/// cut from one description, so they carry one `o=` line: the same session,
/// from the same origin. RFC 8866 makes `o=` (less its version) the
/// session's globally unique identifier, so two files that share it are
/// two halves of one thing by the source's own word.
///
/// IS-04's `source_id` would have been the other candidate, and is not
/// one: an IS-04 source has a format, so a video flow and an audio flow
/// never share one, and LunaLux's node mints a source per sender besides.
///
/// Only senders of the anchor's own device are asked, each for its file,
/// and exactly one must agree — two answers is ambiguity, and ambiguity
/// answers `None` here as everywhere else in the search. `fetch` is the
/// transport-file read, passed in so the rule can be tested without a node.
fn in_same_session<'a>(
    all: &'a [lunalux_nmos::Sender],
    anchor: &lunalux_nmos::Sender,
    anchor_sdp: &str,
    fetch: impl Fn(&lunalux_nmos::Sender) -> Option<String>,
) -> Option<&'a lunalux_nmos::Sender> {
    let session = session_of(anchor_sdp)?;
    let mut matching = all.iter().filter(|other| {
        other.essence == Essence::Audio
            && other.id != anchor.id
            && other.device_id == anchor.device_id
            && fetch(other).and_then(|sdp| session_of(&sdp)).as_ref() == Some(&session)
    });
    match (matching.next(), matching.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// One receiver a route from a sender reaches, for re-patching it (N-31).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub to_node: String,
    pub receiver_id: String,
    /// What to call it in a sentence: `<receiver> on <node>`.
    pub name: String,
}

/// Every receiver on the network that is switched on and listening to
/// `sender_id` on this machine's own node (N-31): the ones the view credits
/// to it, and any listening to `was_sending_to` — where it sent before its
/// description changed. The second reading is what keeps a route found when
/// the change moved the sender's group and the view has already re-read it.
pub fn listeners_of(
    routing: &Routing,
    sender_id: &str,
    was_sending_to: Option<&str>,
) -> Vec<Listener> {
    let Some(this) = routing.nodes.iter().find(|node| node.is_self) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for node in &routing.nodes {
        for destination in node.devices.iter().flat_map(|device| &device.destinations) {
            let credited = destination.source_node.as_deref() == Some(this.key.as_str())
                && destination.source_id.as_deref() == Some(sender_id);
            let same_group =
                was_sending_to.is_some_and(|was| destination.listening_to.as_deref() == Some(was));
            if destination.receiving && (credited || same_group) {
                found.push(Listener {
                    to_node: node.key.clone(),
                    receiver_id: destination.id.clone(),
                    name: format!("{} on {}", destination.name, node.label),
                });
            }
        }
    }
    found
}

/// Where a transport file sends, as a destination's `listening_to` spells
/// it — `239.21.10.1:5004` — or `None` when it does not parse.
pub fn sends_to(sdp: &str) -> Option<String> {
    let parsed = lunalux_sdp::parse(sdp).ok()?.description;
    // The first essence: a picture's file leads with its picture, and a
    // sound's file is only its sound.
    let media = parsed.media.first()?;
    let address = media
        .connection
        .as_ref()
        .or(parsed.connection.as_ref())
        .map(|connection| connection.address.clone())?;
    Some(
        lunalux_nmos::Destination {
            ip: address,
            port: media.port,
        }
        .to_string(),
    )
}

/// A transport file's session identity: its `o=` line without the version,
/// which RFC 8866 §5.2 says changes whenever the description does.
fn session_of(sdp: &str) -> Option<lunalux_sdp::model::Origin> {
    let origin = lunalux_sdp::parse(sdp).ok()?.description.origin;
    Some(lunalux_sdp::model::Origin {
        sess_version: String::new(),
        ..origin
    })
}

/// The sentence for a sender this controller did not start.
///
/// Leave-as-found's first and widest rule: whoever switched that sender on
/// meant to, and an unpatch is not a mandate to undo somebody else's
/// decision. Said out loud rather than silently, because "my stream is
/// still running" is exactly what an operator needs to know (M6-07).
fn left_as_found(route: &Route, node: &str) -> String {
    format!(
        "{} is left sending — it was already sending before this route was made.",
        called(node, &route.sender_name)
    )
}

/// Switches the sender off, or says why it was left alone.
///
/// Free rather than a method so the decision can be driven against a node
/// directly: "does an unpatch cut somebody else's stream" is the one
/// question in this file worth being sure about, and it must be answerable
/// in a test without a network to browse.
fn settle_sender_with(source: Talking<'_>, route: &Route, still: &[String]) -> String {
    let (node, _) = source;
    if !still.is_empty() {
        return format!(
            "{} is left sending: {} still routed from it.",
            called(node, &route.sender_name),
            and_list(still)
        );
    }
    stop_sender(source, &route.sender_id, &route.sender_name)
}

/// Switches a sender off, and says what the device then reported — the
/// same honesty every other action here gets.
fn stop_sender(source: Talking<'_>, sender_id: &str, sender_name: &str) -> String {
    let (node, client) = source;
    let from = called(node, sender_name);
    let sender = match client
        .senders()
        .map_err(|e| explain(node, &e))
        .and_then(|senders| {
            senders
                .into_iter()
                .find(|sender| sender.id == sender_id)
                .ok_or_else(|| format!("{node} no longer lists {sender_name}"))
        }) {
        Ok(sender) => sender,
        Err(problem) => {
            return format!("{from} is left sending: {problem}.");
        }
    };
    if let Err(e) = client.set_transmitting(&sender, false) {
        return format!("{from} is left sending: {}", Explained(&e));
    }
    std::thread::sleep(SETTLE);
    match client.active(&sender) {
        Ok(state) if !state.transmitting => format!(
            "{from} was switched off again — this controller had started it, \
             and nothing else is routed from it."
        ),
        Ok(_) => format!(
            "{from} was told to stop, but it says it is still sending — look \
             at the box itself."
        ),
        Err(e) => format!(
            "{from} was switched off, but that could not be confirmed: {}",
            Explained(&e)
        ),
    }
}

/// Turns one sender on or off (N-21), and says what the device then
/// reported.
///
/// **Only `master_enable` moves.** [`NmosClient::set_transmitting`] sends
/// `master_enable` and its immediate activation and nothing else, so the
/// sender's addresses and format stay exactly as the box kept them.
///
/// **One request, never repeated.** A sender already in the asked-for
/// state is left alone, and a refusal is reported, not retried: a
/// converter that has wedged refuses every request, and asking again only
/// adds noise on the way to a power cycle (`lib-bench-receivers.sh`).
///
/// `receiving` names whatever is receiving it; Off is refused while it
/// names anything.
fn switch_sender(
    source: Talking<'_>,
    sender_id: &str,
    on: bool,
    receiving: &[String],
) -> Result<String, String> {
    let (node, client) = source;
    let word = if on { "on" } else { "off" };
    let sender = client
        .senders()
        .map_err(|e| explain(node, &e))?
        .into_iter()
        .find(|sender| sender.id == sender_id)
        .ok_or_else(|| format!("{node} no longer has that output — the list has moved on."))?;
    let who = called(node, &listing_name(&sender.label, &sender.description).0);
    if !on && !receiving.is_empty() {
        return Err(format!(
            "{who} is left on: {} receiving it.",
            and_list(receiving)
        ));
    }
    let state = client
        .active(&sender)
        .map_err(|e| format!("{who} cannot say whether it is on: {}", Explained(&e)))?;
    // N-27: a sender already on is not an error, and is said as it is —
    // with nothing on its input when IS-04 says nothing goes out.
    if state.transmitting && on {
        return Ok(if sender.subscription_active {
            format!("{who} is on.")
        } else {
            format!("{who} is on. Nothing is coming in on its input.")
        });
    }
    if state.transmitting == on {
        return Ok(format!("{who} is already {word}."));
    }
    client
        .set_transmitting(&sender, on)
        .map_err(|e| would_not(&who, on, &e))?;
    // The device needs a moment before its own answer is true.
    std::thread::sleep(SETTLE);
    match client.active(&sender) {
        Ok(state) if state.transmitting == on => Ok(format!("{who} is {word}.")),
        Ok(_) => Err(format!(
            "{who} was told to turn {word}, but it says it has not.\nLook at the box itself."
        )),
        Err(e) => Ok(format!(
            "{who} was told to turn {word}, but that could not be confirmed: {}",
            Explained(&e)
        )),
    }
}

/// Turns on every sender on one device that is off (N-21) — what a power
/// cycle switched off, in one action.
///
/// One request per sender that is off, none to a sender already on, and
/// none repeated ([`switch_sender`]'s rules, for each). The device is then
/// given one moment to settle, not one per sender, and each is read back.
/// `Err` when any sender is not on afterwards: the sentence says which
/// did turn on, and why each of the others did not.
fn switch_device_on(source: Talking<'_>, device_id: &str, device: &str) -> Result<String, String> {
    let (node, client) = source;
    let senders: Vec<lunalux_nmos::Sender> = client
        .senders()
        .map_err(|e| explain(node, &e))?
        .into_iter()
        .filter(|sender| sender.device_id == device_id)
        .collect();
    if senders.is_empty() {
        return Err(format!("{device} lists no senders to turn on."));
    }
    let name = |sender: &lunalux_nmos::Sender| listing_name(&sender.label, &sender.description).0;
    let mut already = 0;
    let mut asked = Vec::new();
    let mut problems = Vec::new();
    for sender in &senders {
        match client.active(sender) {
            Ok(state) if state.transmitting => already += 1,
            Ok(_) => match client.set_transmitting(sender, true) {
                Ok(()) => asked.push(sender),
                Err(e) => problems.push(would_not(&name(sender), true, &e)),
            },
            Err(e) => problems.push(format!(
                "{} cannot say whether it is on: {}",
                name(sender),
                Explained(&e)
            )),
        }
    }
    if !asked.is_empty() {
        std::thread::sleep(SETTLE);
    }
    let mut turned = 0;
    let mut unconfirmed = 0;
    for sender in asked {
        match client.active(sender) {
            Ok(state) if state.transmitting => turned += 1,
            Ok(_) => problems.push(format!(
                "{} was told to turn on, but it says it has not.",
                name(sender)
            )),
            Err(_) => unconfirmed += 1,
        }
    }

    let total = senders.len();
    let mut lines = Vec::new();
    lines.push(match (turned, problems.is_empty()) {
        (0, true) if unconfirmed == 0 => format!("Every sender on {device} is already on."),
        (0, false) => format!("No sender on {device} turned on."),
        (n, true) if n + already == total => format!("Turned on {}.", senders_on(n, device)),
        (n, _) => format!("Turned on {n} of {total} senders on {device}."),
    });
    if already > 0 && (turned > 0 || !problems.is_empty()) {
        lines.push(match already {
            1 => "1 was already on.".to_string(),
            n => format!("{n} were already on."),
        });
    }
    if unconfirmed > 0 {
        lines.push(format!(
            "{unconfirmed} did not say whether they turned on. Their rows will."
        ));
    }
    let ok = problems.is_empty();
    lines.extend(problems);
    let message = lines.join("\n");
    if ok {
        Ok(message)
    } else {
        Err(message)
    }
}

/// `17 senders on BMD Unit A`, or `the one sender on BMD Unit A`.
fn senders_on(count: usize, device: &str) -> String {
    match count {
        1 => format!("the one sender on {device}"),
        n => format!("{n} senders on {device}"),
    }
}

/// Why a sender would not turn on or off, in a sentence: the device's own
/// words when it gave any, and otherwise what every refusal here says.
fn would_not(who: &str, on: bool, error: &NmosError) -> String {
    let word = if on { "on" } else { "off" };
    match error {
        NmosError::Refused { detail, .. } => match device_words(detail) {
            Some(words) => format!("{who} would not turn {word}. The device said: \"{words}\""),
            None => format!("{who} would not turn {word}: {}", Explained(error)),
        },
        _ => format!("{who} would not turn {word}: {}", Explained(error)),
    }
}

/// What a device said when it refused, from the first line of its answer:
/// the `error` of an IS-05 error document, or the line itself when it is
/// plain text. `None` when there is nothing a person could read.
fn device_words(detail: &str) -> Option<String> {
    let detail = detail.trim();
    if detail.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(detail) {
        Ok(document) => document
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|words| !words.is_empty())
            .map(str::to_string),
        // A JSON document cut off at its first line is not words.
        Err(_) if detail.starts_with(['{', '[']) => None,
        Err(_) => Some(detail.to_string()),
    }
}

/// Everything the routing view says is still listening to `destination`,
/// by name, other than the receiver named in `except`.
///
/// The routing view is as old as the last poll, which is the right kind of
/// wrong here: a route made in the last five seconds and not yet seen
/// makes this answer *shorter*, and the caller only ever uses a short
/// answer to leave a sender alone — never to switch one off. Combined with
/// the sender's own `receiver_id` at the call site.
fn other_routes_to(routing: &Routing, destination: &str, except: (&str, &str)) -> Vec<String> {
    let (except_node, except_receiver) = except;
    let mut names = Vec::new();
    for node in &routing.nodes {
        for device in &node.devices {
            for listener in &device.destinations {
                if node.key == except_node && listener.id == except_receiver {
                    continue;
                }
                if listener.receiving && listener.listening_to.as_deref() == Some(destination) {
                    names.push(called(&node.label, &listener.name));
                }
            }
        }
    }
    names
}

/// A receiver id as the panel names it, for a sentence about a route this
/// controller did not make.
fn name_of_receiver(routing: &Routing, receiver_id: &str) -> Option<String> {
    routing.nodes.iter().find_map(|node| {
        node.devices.iter().find_map(|device| {
            device
                .destinations
                .iter()
                .find(|listener| listener.id == receiver_id)
                .map(|listener| called(&node.label, &listener.name))
        })
    })
}

/// `a`, `a and b`, `a, b and c` — a list of names in a sentence, with the
/// verb that follows agreeing with it.
fn and_list(names: &[String]) -> String {
    let joined = match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    match names.len() {
        1 => format!("{joined} is"),
        _ => format!("{joined} are"),
    }
}

/// Switches a receiver off. Confirmed from the device's own answer, the
/// same honesty a patch gets.
fn unpatch_on(target: Talking<'_>, receiver_id: &str) -> Result<String, String> {
    let (node, client) = target;
    let receiver = client
        .receivers()
        .map_err(|e| explain(node, &e))?
        .into_iter()
        .find(|receiver| receiver.id == receiver_id)
        .ok_or_else(|| format!("{node} no longer has that input — the list has moved on."))?;
    client
        .disconnect_receiver(&receiver)
        .map_err(|e| explain(node, &e))?;
    std::thread::sleep(SETTLE);
    let what = called(
        node,
        &listing_name(&receiver.label, &receiver.description).0,
    );
    Ok(match client.receiver_active(&receiver) {
        Ok(state) if !state.enabled => format!("Unpatched {what}."),
        Ok(_) => format!("{what} was told to stop, but it says it is still receiving."),
        Err(e) => format!(
            "Unpatched {what}, but that could not be confirmed: {}",
            Explained(&e)
        ),
    })
}

/// The name to put in a list, and the other one the device also gave.
///
/// IS-04 gives every resource a `label` and a `description` and says only
/// that both are human-readable, so devices split them differently — and
/// the two on this bench split them *three* ways:
///
/// - The converter's **senders** label all three of a channel `SDI 1` and
///   describe them `SDI 1`, `SDI 1/Audio`, `SDI 1/Ancillary`. Listing
///   those by label gives three identical rows.
/// - Its **receivers** put the same distinction in the label instead, and
///   repeat it in the description.
/// - LunaLux's own node labels its demo sender by what it is sending and
///   describes it by where — two different facts, neither containing the
///   other.
///
/// So the rule is not "label" or "description" but **whichever says more,
/// and never one repeated inside the other**: when the description is the
/// label plus something (`SDI 1` → `SDI 1/Audio`) it is the whole name and
/// there is no second line; otherwise the label leads and the description
/// follows underneath. That is what the brief's "listed by label" needs to
/// mean for a panel where three rows would otherwise read the same.
///
/// The sentence a patch produces uses the same first half, so it names
/// what the operator actually clicked.
fn listing_name(label: &str, description: &str) -> (String, Option<String>) {
    let label = label.trim();
    let description = description.trim();
    match (label.is_empty(), description.is_empty()) {
        (true, true) => ("unnamed".to_string(), None),
        (true, false) => (description.to_string(), None),
        (false, true) => (label.to_string(), None),
        // The description is the label and then some — including the case
        // where they are the same — so it is the only name worth showing.
        (false, false) if description.starts_with(label) => (description.to_string(), None),
        (false, false) => (label.to_string(), Some(description.to_string())),
    }
}

/// What a sender or receiver is called away from its own node's heading:
/// the node first, then its own name — `BMD_Unit_A · SDI 1`,
/// `the-brain · Pattern 1` (N-28, MV-18's tile spelling). Host first,
/// because two machines' `SDI 1` or `Program` are told apart by the part
/// a narrow column would otherwise cut. A LunaLux label already leads
/// with its machine (`the-brain · Pattern 1` on `the-brain`) and keeps it
/// once.
pub(crate) fn called(node: &str, name: &str) -> String {
    let separator = lunalux_config::STREAM_NAME_SEPARATOR;
    if name == node || name.starts_with(&format!("{node}{separator}")) {
        return name.to_string();
    }
    format!("{node}{separator}{name}")
}

/// One sentence and its small print, joined the way the panel shows a
/// refusal: what is wrong, then what to do about it.
fn explain(node: &str, error: &lunalux_nmos::NmosError) -> String {
    format!("{node}: {}", Explained(error))
}

/// Replaces the entry `fresh` belongs to, matched by key, or adds it if
/// this is the first time this pass has seen that node.
///
/// Never truncates and rebuilds: a list update in place is what keeps a
/// node discovery still knows about from ever being briefly absent from a
/// published view (R-29).
fn upsert(nodes: &mut Vec<NodeView>, fresh: NodeView) {
    match nodes.iter_mut().find(|node| node.key == fresh.key) {
        Some(existing) => *existing = fresh,
        None => nodes.push(fresh),
    }
}

/// What to publish for a node that just failed to answer, given what it
/// answered last time.
///
/// Dropping it is the behaviour R-29 exists to remove, and silently
/// keeping the old devices/sources/destinations with no sign anything is
/// wrong would let a genuinely gone-quiet node sit there looking healthy
/// forever. So neither: the previous devices stay, and the note says this
/// read failed and what is shown is what it last reported.
fn stale_with_note(previous: NodeView, fresh: NodeView) -> NodeView {
    let note = match &fresh.note {
        Some(reason) => format!("{reason} Showing what it last reported."),
        None => format!(
            "{} did not answer this time. Showing what it last reported.",
            previous.label
        ),
    };
    NodeView {
        note: Some(note),
        detail: fresh.detail,
        reachable: false,
        // Not inherited from `previous`, deliberately: the panel disables
        // Patch on `!can_be_routed`, and offering to route through a node
        // that just failed to answer is a promise this controller cannot
        // keep. `read_node`'s own failure path sets it false for the same
        // reason — showing what a node last reported is informative,
        // offering to act on it is not. A later pass that succeeds turns
        // it back on.
        can_be_routed: false,
        ..previous
    }
}

fn run(shared: &Arc<Shared>, directory: &Arc<NodeDirectory>) {
    // What the poll remembers of each node between passes (N-26), by key.
    let mut memories: HashMap<String, NodeMemory> = HashMap::new();
    // The first pass happens immediately: a page opened while the poll
    // timer is halfway through should not show an empty panel for five
    // seconds and let the operator conclude there is nothing there.
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        // An action asked for this pass: what it switched is read back
        // from IS-05 once, in case a device's IS-04 lags (N-26).
        let after_action = shared.wanted.swap(false, Ordering::AcqRel);
        let found = directory.directory();
        // What was published before this pass started, so a node discovery
        // still lists never has to sit at "not read yet" — it starts this
        // pass showing what it showed last, and only changes once its own
        // turn comes. A node discovery has stopped listing is dropped here,
        // by simply not being carried forward: that is the one way a node
        // is allowed to leave (R-29).
        let previous = shared
            .routing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .nodes
            .clone();
        let mut routing = Routing {
            supported: found.supported,
            running: found.running,
            message: found.message.clone(),
            // The App fills this in on the way out (`App::routing`): the
            // controller has no view of this machine's own settings.
            self_note: None,
            network_note: None,
            nodes: found
                .nodes
                .iter()
                .filter_map(|summary| previous.iter().find(|node| node.key == summary.name))
                .cloned()
                .collect(),
        };
        // A node discovery has stopped listing is forgotten here too.
        memories.retain(|key, _| found.nodes.iter().any(|summary| &summary.name == key));
        for summary in &found.nodes {
            let Some(node) = directory.node(&summary.name) else {
                continue;
            };
            let memory = memories.entry(summary.name.clone()).or_default();
            // Backed off after failing or answering slowly (N-26): it keeps
            // what it last showed, and is not asked until its pause is over.
            // An action still gets a pass at once, but not a backed-off
            // node's: the click's own reads told it what they found.
            if memory.backoff.resting() {
                continue;
            }
            let stale = previous.iter().find(|node| node.key == summary.name);
            let asked = std::time::Instant::now();
            let fresh = read_node(&node, summary.is_self, memory, after_action);
            memory
                .backoff
                .judge(&fresh.label, fresh.reachable, asked.elapsed());
            // A node that failed to answer this time round is worse off
            // shown empty than shown as it last was: the read that just
            // failed is not the read that filled in what is on it. Only a
            // node with nothing remembered yet — its very first read —
            // falls back to the empty-with-a-note shape `read_node` builds.
            let fresh = match stale {
                Some(stale) if !fresh.reachable => stale_with_note(stale.clone(), fresh),
                _ => fresh,
            };
            upsert(&mut routing.nodes, fresh);
            // Published as each node is read, so one unplugged device
            // cannot hold up the rest of the panel — and, since `nodes`
            // was seeded above, that publish is never missing a node
            // discovery still knows about (R-29).
            attribute_sources(&mut routing);
            attribute_remembered(&mut routing, &remembered(shared));
            judge_signal(&mut routing);
            publish(shared, &routing);
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
        }
        attribute_sources(&mut routing);
        attribute_remembered(&mut routing, &remembered(shared));
        judge_signal(&mut routing);
        publish(shared, &routing);

        // N-26: the converters' pace is set by whether anybody is looking.
        let pause = if shared.watched() { POLL } else { IDLE_POLL };
        let deadline = std::time::Instant::now() + pause;
        while std::time::Instant::now() < deadline {
            if shared.stop.load(Ordering::Acquire) || shared.wanted.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// What the poll remembers of one node between passes (N-26), so a steady
/// pass asks it only for its lists: `/self`, `/devices`, `/senders`,
/// `/flows`, `/receivers` — five requests, where every pass used to cost a
/// converter 32 (a transport file and an IS-05 `active` per sender, an
/// IS-05 `active` per receiver, each a new connection, each retried twice).
#[derive(Debug, Default)]
struct NodeMemory {
    /// Each sender's IS-04 `version` as last listed.
    sender_versions: HashMap<String, String>,
    /// Each sender's transport file, read at an IS-04 `version`.
    streams: HashMap<String, Remembered<StreamFacts>>,
    /// Each receiver's IS-05 `active`, read at an IS-04 `version`.
    receivers: HashMap<String, Remembered<ReceiverFacts>>,
    /// Which refreshable read this pass makes ([`NodeMemory::refresh_pick`]).
    cursor: usize,
    backoff: Backoff,
}

impl NodeMemory {
    /// The one read this pass refreshes whatever IS-04 says, round-robin:
    /// every receiver's IS-05 `active`, and every transport file that
    /// could not be read (N-26).
    ///
    /// A receiver because a device need not move a receiver's IS-04
    /// `version` when another controller patches it — the converters'
    /// fixtures show IS-05 patched beside `subscription.active: false` — so
    /// a route made elsewhere is still seen within a pass per receiver. A
    /// failed transport file because a converter's input coming alive need
    /// not move it either. One a pass keeps a steady pass at six requests.
    fn refresh_pick(&mut self, receivers: &[String], failed_streams: &[String]) -> Option<String> {
        let count = receivers.len() + failed_streams.len();
        if count == 0 {
            return None;
        }
        let pick = self.cursor % count;
        self.cursor = self.cursor.wrapping_add(1);
        receivers.iter().chain(failed_streams).nth(pick).cloned()
    }
}

/// Something read off a node at one IS-04 `version` of its resource.
#[derive(Debug, Clone)]
struct Remembered<T> {
    version: String,
    value: T,
    /// Whether the read failed, which makes it a candidate for
    /// [`NodeMemory::refresh_pick`].
    failed: bool,
}

/// What a sender's transport file says, in the shape a [`SourceView`]
/// takes it.
#[derive(Debug, Clone, Default)]
struct StreamFacts {
    format: Option<String>,
    destination: Option<String>,
    media_type: Option<String>,
    max_udp: Option<u32>,
    note: Option<String>,
}

impl StreamFacts {
    fn of(read: &Result<lunalux_nmos::SentStream, NmosError>) -> StreamFacts {
        StreamFacts {
            format: read.as_ref().ok().map(|f| f.label()),
            destination: read
                .as_ref()
                .ok()
                .and_then(|f| f.destination())
                .map(ToString::to_string),
            media_type: read.as_ref().ok().map(|f| f.media_type()),
            // A sender with nothing plugged into it is the normal state of
            // an idle bench, so it is described rather than reported as a
            // failure.
            max_udp: match read {
                Ok(lunalux_nmos::SentStream::Video(video)) => video.max_udp,
                _ => None,
            },
            note: read.as_ref().err().map(ToString::to_string),
        }
    }
}

/// What a receiver's IS-05 `active` says: what it is listening to, and
/// whether it is switched on.
#[derive(Debug, Clone, Default)]
struct ReceiverFacts {
    listening_to: Option<Destination>,
    enabled: bool,
}

/// How long the poll leaves a node that failed or answered slowly (N-26).
#[derive(Debug, Default)]
struct Backoff {
    /// The current pause; zero while the node answers well.
    pause: Duration,
    /// Not asked again before this.
    until: Option<std::time::Instant>,
}

impl Backoff {
    /// Whether the node is still resting.
    fn resting(&self) -> bool {
        self.until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// One read of the node, `reachable` or not, that took `took`: a
    /// failure or a slow answer (over half [`NODE_TIMEOUT`]) doubles the
    /// pause, said once in the log; the first good answer resets it.
    fn judge(&mut self, label: &str, reachable: bool, took: Duration) {
        let slow = took > NODE_TIMEOUT / 2;
        if reachable && !slow {
            if !self.pause.is_zero() {
                lunalux_log::say!(
                    "connections: {label} answers again; reading it every pass again"
                );
            }
            *self = Backoff::default();
            return;
        }
        let first = self.pause.is_zero();
        self.pause = if first {
            BACKOFF_FIRST
        } else {
            (self.pause * 2).min(BACKOFF_CAP)
        };
        self.until = Some(std::time::Instant::now() + self.pause);
        if first {
            let what = if reachable {
                format!("answered slowly ({} ms)", took.as_millis())
            } else {
                "did not answer".to_string()
            };
            lunalux_log::say!(
                "connections: {label} {what}; leaving it {} s, then longer each time until \
                 it answers well (at most {} s)",
                self.pause.as_secs(),
                BACKOFF_CAP.as_secs()
            );
        }
    }
}

/// A snapshot of what this controller has routed, for the rebuild to
/// credit destinations the wire could not account for. Taken as a copy
/// rather than held: the routing lock is taken inside `publish`, and the
/// two are not worth nesting.
fn remembered(shared: &Arc<Shared>) -> Vec<Route> {
    shared
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn publish(shared: &Arc<Shared>, routing: &Routing) {
    *shared
        .routing
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = routing.clone();
}

/// Reads one node into the shape the panel renders.
///
/// N-26: from `memory`, everything that cannot have changed since the last
/// pass — a transport file whose sender's IS-04 `version` has not moved, a
/// receiver's IS-05 `active` likewise — and a sender's on/off from IS-04's
/// `subscription.active` where that says active, and from IS-05 only where
/// it does not (N-27). Plus one round-robin
/// refresh a pass ([`NodeMemory::refresh_pick`]). `after_action` reads a
/// sender whose `version` moved back from IS-05 once, in case the device's
/// IS-04 lags its own switch, and every receiver's `active` again.
fn read_node(
    node: &DiscoveredNode,
    is_self: bool,
    memory: &mut NodeMemory,
    after_action: bool,
) -> NodeView {
    let mut view = NodeView {
        key: node.name.clone(),
        label: node.name.clone(),
        endpoint: node.endpoint(),
        is_self,
        reachable: false,
        can_be_routed: false,
        note: None,
        detail: None,
        devices: Vec::new(),
    };

    let client = match node.client_with_timeout(NODE_TIMEOUT) {
        // N-26: one attempt a read. A node that did not answer is asked
        // again on a later pass — after a pause — never thrice in a second.
        Ok(client) => client.with_read_attempts(1),
        Err(error) => {
            view.note = Some(format!("{error} {}", error.what_to_do()));
            view.detail = Some(error.detail()).filter(|d| !d.is_empty());
            return view;
        }
    };
    // One at a time, and the first that fails ends this node's pass
    // (N-26): asking a node for its senders after it could not list its
    // devices is two more connections to a box that is already struggling.
    let failed = |view: &mut NodeView, error: NmosError| {
        view.note = Some(format!("{error} {}", error.what_to_do()));
        view.detail = Some(error.detail()).filter(|d| !d.is_empty());
    };
    match client.node_label() {
        Ok(label) => view.label = label,
        // Not answering, or not answering in HTTP: nothing after this
        // would either. A refusal (no `/self` served) carries on.
        Err(error @ (NmosError::Unreachable { .. } | NmosError::NotAnNmosDevice { .. })) => {
            failed(&mut view, error);
            return view;
        }
        // Answering, but not with a name: the address stands in for one.
        Err(_) => {}
    }
    let client = client.called(&view.label);
    let devices = match client.devices() {
        Ok(devices) => devices,
        Err(error) => {
            failed(&mut view, error);
            return view;
        }
    };
    let senders = match client.senders() {
        Ok(senders) => senders,
        Err(error) => {
            failed(&mut view, error);
            return view;
        }
    };
    let receivers = match client.receivers() {
        Ok(receivers) => receivers,
        Err(error) => {
            failed(&mut view, error);
            return view;
        }
    };
    view.reachable = true;

    // Which senders moved since the last pass: a moved one may have a new
    // transport file, and after an action is read back from IS-05.
    // A sender this poll has not seen before has not moved: its first
    // read is a list, not something an action changed.
    let moved: Vec<String> = senders
        .iter()
        .filter(|sender| {
            memory
                .sender_versions
                .get(&sender.id)
                .is_some_and(|known| known != &sender.version)
        })
        .map(|sender| sender.id.clone())
        .collect();
    memory.sender_versions = senders
        .iter()
        .map(|sender| (sender.id.clone(), sender.version.clone()))
        .collect();
    memory
        .streams
        .retain(|id, _| senders.iter().any(|sender| &sender.id == id));
    memory
        .receivers
        .retain(|id, _| receivers.iter().any(|receiver| &receiver.id == id));

    // This pass's one refresh, whatever IS-04 says (N-26).
    let receiver_ids: Vec<String> = receivers.iter().map(|r| r.id.clone()).collect();
    let failed_streams: Vec<String> = senders
        .iter()
        .filter(|sender| {
            memory
                .streams
                .get(&sender.id)
                .is_some_and(|known| known.failed)
        })
        .map(|sender| sender.id.clone())
        .collect();
    let refresh = memory.refresh_pick(&receiver_ids, &failed_streams);

    // What every receiver here is listening to, read once so a source can
    // be matched to it below — from IS-05 when it is new to this poll, when
    // its IS-04 `version` moved, after an action, or on its round-robin
    // turn (N-26); from memory otherwise.
    let mut listening: Vec<(String, Option<Destination>, bool)> = Vec::new();
    for receiver in &receivers {
        let known = memory
            .receivers
            .get(&receiver.id)
            .filter(|known| known.version == receiver.version)
            .filter(|_| !after_action && refresh.as_ref() != Some(&receiver.id));
        let facts = match known {
            Some(known) => known.value.clone(),
            None => {
                let read = client.receiver_active(receiver);
                let facts = match &read {
                    Ok(state) => ReceiverFacts {
                        listening_to: state.listening_to.clone(),
                        enabled: state.enabled,
                    },
                    Err(_) => ReceiverFacts::default(),
                };
                memory.receivers.insert(
                    receiver.id.clone(),
                    Remembered {
                        version: receiver.version.clone(),
                        value: facts.clone(),
                        failed: read.is_err(),
                    },
                );
                facts
            }
        };
        listening.push((receiver.id.clone(), facts.listening_to, facts.enabled));
    }

    for device in &devices {
        let can_route = device.connection_api(&view.label);
        view.can_be_routed |= can_route.is_ok();
        let asks = can_route.is_ok();
        let refusal = can_route.err();

        let sources = senders
            .iter()
            .filter(|sender| sender.device_id == device.id)
            .map(|sender| {
                // Every essence, not just video: an audio output is a
                // thing an operator routes, and a panel that could only
                // describe pictures greyed the audio senders out as
                // "not sending a picture" — which made the *manual* audio
                // patch impossible as well as the automatic one
                // (NMOS-FIX-01).
                // The transport file only when it can have changed (N-26).
                let format = match memory
                    .streams
                    .get(&sender.id)
                    .filter(|known| known.version == sender.version)
                    .filter(|_| refresh.as_ref() != Some(&sender.id))
                {
                    Some(known) => known.value.clone(),
                    None => {
                        let read = client.sent_stream(sender);
                        let facts = StreamFacts::of(&read);
                        memory.streams.insert(
                            sender.id.clone(),
                            Remembered {
                                version: sender.version.clone(),
                                value: facts.clone(),
                                failed: read.is_err(),
                            },
                        );
                        facts
                    }
                };
                let (name, also_called) = listing_name(&sender.label, &sender.description);
                // Said only of a device that has a connection API: one
                // without it cannot be switched, and its rows offer no
                // switch. On/off is IS-05 `master_enable` (N-27). IS-04's
                // `subscription.active` on the bench converters means
                // *transmitting*: a sender switched on with nothing on its
                // input reads false there. So a sender IS-04 says is active
                // is on, at no cost, and only one it says is not is asked
                // IS-05 — three reads a pass on a converter with three
                // empty inputs, not nine. Right after an action a sender
                // whose IS-04 moved is read back from IS-05 too, in case a
                // device's IS-04 lags its own switch. A read that fails
                // cannot say, which is not off.
                let sending = if !asks {
                    None
                } else if !sender.subscription_active
                    || (after_action && moved.contains(&sender.id))
                {
                    client.active(sender).ok().map(|state| state.transmitting)
                } else {
                    Some(true)
                };
                let signal_in = sending.filter(|on| *on).map(|_| sender.subscription_active);
                SourceView {
                    id: sender.id.clone(),
                    name,
                    also_called,
                    essence: sender.essence.to_string(),
                    format: format.format,
                    destination: format.destination,
                    media_type: format.media_type,
                    max_udp: format.max_udp,
                    note: format.note,
                    sending,
                    signal_in,
                    received_by: Vec::new(),
                    // Said by `classify`, which knows which nodes are
                    // LunaLux engines; a controller reading one node does
                    // not.
                    kind: SourceKind::ThirdParty,
                }
            })
            .collect();

        let destinations = receivers
            .iter()
            .filter(|receiver| receiver.device_id == device.id)
            .map(|receiver| {
                let state = listening.iter().find(|(id, _, _)| id == &receiver.id);
                let listening_to = state.and_then(|(_, destination, _)| destination.clone());
                let (name, also_called) = listing_name(&receiver.label, &receiver.description);
                DestinationView {
                    id: receiver.id.clone(),
                    name,
                    also_called,
                    essence: receiver.essence.to_string(),
                    receiving: state.is_some_and(|(_, _, enabled)| *enabled),
                    listening_to: listening_to.as_ref().map(ToString::to_string),
                    source: None,
                    source_node: None,
                    source_id: None,
                    note: refusal
                        .as_ref()
                        .map(|error| format!("{error} {}", error.what_to_do())),
                    media_types: receiver.media_types.clone(),
                    signal: None,
                    signal_by: None,
                    signal_reason: None,
                    two_senders: false,
                    broken: None,
                    max_udp: receiver.max_udp,
                }
            })
            .collect();

        view.devices.push(DeviceView {
            id: device.id.clone(),
            name: device.display_name().to_string(),
            sources,
            destinations,
        });
    }

    // In the order a person reads them, not the order the box happened to
    // list them in — the bench converter answers SDI 3, SDI 1, SDI 2, and
    // an operator scanning a column for "SDI 2" should not have to. The
    // same rule `video_senders` has followed since M2-08.
    view.devices.sort_by(|a, b| a.name.cmp(&b.name));
    for device in &mut view.devices {
        device
            .sources
            .sort_by(|a, b| (&a.name, &a.also_called).cmp(&(&b.name, &b.also_called)));
        device
            .destinations
            .sort_by(|a, b| (&a.name, &a.also_called).cmp(&(&b.name, &b.also_called)));
    }

    if view.devices.is_empty() {
        view.note = Some(format!(
            "{} is answering but lists nothing to route.",
            view.label
        ));
    }
    view
}

/// Refuse a route to a receiver that says it cannot take `media_type`
/// (OBS-10) — in the words an operator acts on: what the receiver takes,
/// what the sender is, and where such a flow can go instead.
fn cannot_decode(
    receiver: &lunalux_nmos::Receiver,
    media_type: &str,
    sender_name: &str,
    source_node: &str,
    target_node: &str,
) -> Result<(), String> {
    if receiver.accepts(media_type) {
        return Ok(());
    }
    let from = called(source_node, sender_name);
    Err(format!(
        "{} takes {} only.\n{from} is {media_type}, \
         which it cannot decode.\nRoute it to a receiver that lists {media_type}.",
        called(
            target_node,
            &listing_name(&receiver.label, &receiver.description).0
        ),
        receiver.media_types.join(", "),
    ))
}

/// Refuse a route whose sender's datagrams are bigger than the receiver
/// says it takes (ADR 0035 decision 5) — a receiver that said nothing
/// takes the standard 1460, so a converter is never handed large packets.
/// Said the way [`cannot_decode`] says a codec: what the receiver takes,
/// what the sender is.
fn too_large(
    receiver: &lunalux_nmos::Receiver,
    max_udp: Option<u32>,
    sender_name: &str,
    source_node: &str,
    target_node: &str,
) -> Result<(), String> {
    if receiver.takes_datagram(max_udp) {
        return Ok(());
    }
    let from = called(source_node, sender_name);
    Err(format!(
        "{} {}.\n{from} sends large packets.\n\
         Route it to a LunaLux receiver on a jumbo network, or turn large packets off.",
        called(
            target_node,
            &listing_name(&receiver.label, &receiver.description).0
        ),
        takes_sentence(receiver.max_udp),
    ))
}

/// What a receiver takes, as a sentence's predicate: "takes standard-size
/// packets only", or the largest datagram it named.
fn takes_sentence(max_udp: Option<u32>) -> String {
    match max_udp {
        Some(max) if max > lunalux_nmos::STANDARD_UDP_SIZE_LIMIT => {
            format!("takes packets up to {max} bytes")
        }
        _ => "takes standard-size packets only".to_string(),
    }
}

/// The sentence a route from a large-packet sender says when its receiver
/// reports nothing arriving (ADR 0035 decision 7). NMOS cannot see a
/// switch, and a switch that drops jumbo frames is the likeliest reason.
pub const NOTHING_ARRIVING_JUMBO: &str =
    "Nothing is arriving. Check that the switch passes jumbo frames.";

/// Says what kind of thing every source is (N-20).
///
/// `known` is what this engine can say for certain, by node key and sender
/// id: its own node's senders from the keys they were registered under
/// ([`SourceKind::of_key`]), and every other engine's from its own
/// `/api/v1/engine` document. `engines` are the node keys of the LunaLux
/// engines on the Machines list. A sender on a LunaLux node that neither
/// says — an engine older than this build — is read as a pattern row: the
/// hover N-23 gave every LunaLux sender, and never clickable. Everything
/// else is third-party.
pub fn classify(
    routing: &mut Routing,
    known: &HashMap<(String, String), SourceKind>,
    engines: &[String],
) {
    for node in &mut routing.nodes {
        let engine = node.is_self || engines.contains(&node.key);
        for device in &mut node.devices {
            // An engine older than the Machines list names its device
            // "LunaLux" (`interfaces/engine-api.md`).
            let lunalux = engine || device.name == "LunaLux";
            for source in &mut device.sources {
                source.kind = known
                    .get(&(node.key.clone(), source.id.clone()))
                    .copied()
                    .unwrap_or(if lunalux {
                        SourceKind::Pattern
                    } else {
                        SourceKind::ThirdParty
                    });
            }
        }
    }
}

/// What the network calls a sender, by its IS-04 id: its node's label and
/// its own, as this list shows them — `BMD Unit A · SDI 1` (MV-18). The
/// engine hands it to the node service, so a wall tile the sender is
/// patched into reads the way discovery names it. `None` for a sender the
/// list has not seen.
pub fn sender_name(routing: &Routing, id: &str) -> Option<String> {
    routing.nodes.iter().find_map(|node| {
        node.devices
            .iter()
            .flat_map(|device| &device.sources)
            .find(|source| source.id == id)
            .map(|source| called(&node.label, &source.name))
    })
}

/// Fills in "which sender is sending there" across the whole list.
///
/// Deliberately done over every node at once rather than per node: the
/// case the sprint exists for is a sender on node A feeding a receiver on
/// node B, and a match that only looked within one node would show that
/// route as coming from nowhere.
pub fn attribute_sources(routing: &mut Routing) {
    struct Sending {
        /// The address on the wire, which is what a receiver's `active`
        /// document is matched against.
        to: String,
        /// What to call it in a sentence.
        name: String,
        /// Who it is, for a comparison that is not a string compare —
        /// the same node key and sender id the panel sends back to patch
        /// (UI-03).
        node: String,
        id: String,
    }
    let mut senders: Vec<Sending> = Vec::new();
    for node in &routing.nodes {
        for device in &node.devices {
            for source in &device.sources {
                if let Some(destination) = &source.destination {
                    senders.push(Sending {
                        to: destination.clone(),
                        name: called(&node.label, &source.name),
                        node: node.key.clone(),
                        id: source.id.clone(),
                    });
                }
            }
        }
    }
    for node in &mut routing.nodes {
        for device in &mut node.devices {
            for destination in &mut device.destinations {
                let Some(listening_to) = &destination.listening_to else {
                    continue;
                };
                let sending = senders.iter().find(|sender| &sender.to == listening_to);
                destination.source = sending.map(|sender| sender.name.clone());
                destination.source_node = sending.map(|sender| sender.node.clone());
                destination.source_id = sending.map(|sender| sender.id.clone());
            }
        }
    }
}

/// Fills in what this controller itself routed, where the wire could not
/// say.
///
/// [`attribute_sources`] can only match a receiver to a sender that
/// *publishes where it is sending* — and a sender whose transport file
/// this controller could not read, or that names its destination
/// differently from the way the receiver resolved it, leaves a row that is
/// plainly receiving something attributed to nobody. That is the bench
/// case behind UI-03: the row read `receiving 239.20.20.1:6000` and the
/// page could not tell it was carrying the very source the operator had
/// just patched onto it.
///
/// This controller does know: it wrote the route down ([`Route`]) when it
/// made it. So a destination the wire could not account for is credited to
/// the route we remember for it.
///
/// **The wire always wins.** A remembered route is only consulted where
/// attribution found nothing, because the record is this controller's
/// intent at the time and the network is the truth now — somebody may have
/// re-patched that receiver from a panel we never hear from.
fn attribute_remembered(routing: &mut Routing, routes: &[Route]) {
    // A route holds the sender's bare name and its node *key*; a
    // destination's `source` is read by a person and says
    // "<name> on <node label>". Collected up front because the loop below
    // holds the node list mutably.
    let labels: Vec<(String, String)> = routing
        .nodes
        .iter()
        .map(|node| (node.key.clone(), node.label.clone()))
        .collect();
    for node in &mut routing.nodes {
        for device in &mut node.devices {
            for destination in &mut device.destinations {
                if !destination.receiving || destination.source_node.is_some() {
                    continue;
                }
                let Some(route) = routes
                    .iter()
                    .find(|route| route.to_node == node.key && route.receiver_id == destination.id)
                else {
                    continue;
                };
                let label = labels
                    .iter()
                    .find(|(key, _)| key == &route.from_node)
                    .map_or(route.from_node.as_str(), |(_, label)| label.as_str());
                destination.source = Some(called(label, &route.sender_name));
                destination.source_node = Some(route.from_node.clone());
                destination.source_id = Some(route.sender_id.clone());
            }
        }
    }
}

/// Writes onto every source who is receiving it (N-21): each destination
/// that is receiving and was attributed to it, by name.
///
/// The destination rows already say who they are receiving. This is the
/// same fact read from the other end, so a source row can say it too, and
/// so Turn off is never offered — or carried out, from the API — on a
/// stream somebody is watching. Run from [`judge_signal`], which every
/// rebuild of the view already calls after attribution.
pub(crate) fn credit_listeners(routing: &mut Routing) {
    let mut listening: Vec<(String, String, String)> = Vec::new();
    for node in &routing.nodes {
        for destination in node.devices.iter().flat_map(|device| &device.destinations) {
            if let (true, Some(from), Some(id)) = (
                destination.receiving,
                &destination.source_node,
                &destination.source_id,
            ) {
                listening.push((
                    from.clone(),
                    id.clone(),
                    called(&node.label, &destination.name),
                ));
            }
        }
    }
    for node in &mut routing.nodes {
        for source in node.devices.iter_mut().flat_map(|d| d.sources.iter_mut()) {
            source.received_by = listening
                .iter()
                .filter(|(from, id, _)| *from == node.key && *id == source.id)
                .map(|(_, _, name)| name.clone())
                .collect();
        }
    }
}

/// Lays this machine's receivers' own reports over its destinations
/// (N-13): a patched destination whose receiver has said what it is getting
/// is judged by that — frames within two seconds or not — and marked
/// [`SignalBy::Receiver`], which [`judge_signal`] then leaves alone.
///
/// `reports` is by receiver id. Only this machine's own node: a report is
/// filed on the node service, which is loopback-only (ADR 0020 §4), so
/// another machine's receivers are still judged from their senders until
/// the network view reads their utilization documents (N-12). A report
/// too young to say (joined, no frame yet) leaves the old judgment in
/// place.
pub(crate) fn judge_from_receivers(
    routing: &mut Routing,
    reports: &HashMap<String, lunalux_node_service::ReceiverReport>,
) {
    for node in routing.nodes.iter_mut().filter(|node| node.is_self) {
        for destination in node
            .devices
            .iter_mut()
            .flat_map(|d| d.destinations.iter_mut())
        {
            let report = reports.get(&destination.id);
            let judged = report.and_then(|r| r.signal());
            if let (true, Some(signal)) = (destination.receiving, judged) {
                destination.signal = Some(signal);
                destination.signal_by = Some(SignalBy::Receiver);
                destination.signal_reason = report.and_then(|r| r.reason());
            }
            // N-31: true whether or not frames arrive, so said either way.
            if let (true, Some((first, other))) =
                (destination.receiving, report.and_then(|r| r.two_senders))
            {
                destination.two_senders = true;
                destination.signal_reason = Some(match &destination.listening_to {
                    Some(group) => format!("Two senders on {group}: {first} and {other}."),
                    None => lunalux_node_service::two_senders_reason((first, other)),
                });
            }
        }
    }
}

/// Says which patched destinations have **no signal** (N-11).
///
/// The bench-day finding: Bench relaunched without its pattern row, OBS
/// went black, and this panel said the OBS source was "receiving" —
/// because IS-05 `master_enable` on a receiver says it was *told* to
/// listen, not that anything is arriving. The wall's rule is the one an
/// operator expects: patched and nothing coming is NO SIGNAL.
///
/// No receiver on this network reports frames to a controller, so this
/// judges from the other end of the wire: the source a destination is
/// patched to (found by [`attribute_sources`], or remembered by
/// [`attribute_remembered`]) says whether it is sending. A LunaLux sender
/// is kept honest by its host (a generator that dies is marked idle), so
/// for this machine's own sources this is as good as frames. A patched
/// destination nobody can account for is left unjudged rather than
/// called dead: a stream from outside NMOS is still a stream.
///
/// Called after attribution, and again after the App lays this machine's
/// live sender states over the published view.
///
/// **N-13: the receiver's word first.** A destination whose own receiver
/// has reported what it is getting has already been judged from that
/// report ([`SignalBy::Receiver`], laid on by the App for this machine's
/// receivers) and is left as it is: frames arriving are a signal whatever
/// the sender claims, and a sender claiming to send is no signal if the
/// frames are not arriving. Only a destination with no report falls back
/// to the sender's word, as it did before.
pub(crate) fn judge_signal(routing: &mut Routing) {
    credit_listeners(routing);
    let sending: Vec<(String, String, Option<bool>)> = routing
        .nodes
        .iter()
        .flat_map(|node| {
            node.devices.iter().flat_map(move |device| {
                device
                    .sources
                    .iter()
                    // On with no signal in sends nothing (N-27).
                    .map(move |source| {
                        let sending = source
                            .sending
                            .map(|on| on && source.signal_in != Some(false));
                        (node.key.clone(), source.id.clone(), sending)
                    })
            })
        })
        .collect();
    let large: Vec<(String, String)> = routing
        .nodes
        .iter()
        .flat_map(|node| {
            node.devices
                .iter()
                .flat_map(|device| &device.sources)
                .filter(|source| is_large(source.max_udp))
                .map(move |source| (node.key.clone(), source.id.clone()))
        })
        .collect();
    for node in &mut routing.nodes {
        for device in &mut node.devices {
            for destination in &mut device.destinations {
                if !destination.receiving {
                    destination.signal = None;
                    destination.signal_by = None;
                    destination.signal_reason = None;
                    continue;
                }
                if destination.signal_by == Some(SignalBy::Receiver) {
                    // ADR 0035 decision 7: the receiver says nothing is
                    // arriving, from a sender whose packets a switch may
                    // be dropping. A reason the receiver gave comes first.
                    let jumbo = match (&destination.source_node, &destination.source_id) {
                        (Some(from), Some(id)) => large.iter().any(|(n, s)| n == from && s == id),
                        _ => false,
                    };
                    if destination.signal == Some(false)
                        && destination.signal_reason.is_none()
                        && jumbo
                    {
                        destination.signal_reason = Some(NOTHING_ARRIVING_JUMBO.to_string());
                    }
                    continue;
                }
                destination.signal = match (&destination.source_node, &destination.source_id) {
                    (Some(from), Some(id)) => sending
                        .iter()
                        .find(|(node, sender, _)| node == from && sender == id)
                        .and_then(|(_, _, sending)| *sending),
                    _ => None,
                };
                destination.signal_by = destination.signal.map(|_| SignalBy::Sender);
            }
        }
    }
    judge_broken(routing);
}

/// Whether a declared `MAXUDP` is a large-packet stream's (ADR 0035):
/// above the standard's 1460.
pub fn is_large(max_udp: Option<u32>) -> bool {
    max_udp.is_some_and(|max| max > lunalux_nmos::STANDARD_UDP_SIZE_LIMIT)
}

/// Says which routes are **broken** (N-12, MV-07): a destination patched
/// to a sender whose media type it does not list.
///
/// Patch refuses such a route before it is made ([`cannot_decode`]). It
/// can still come to exist: a wall restarts without the codec it had, and
/// the node keeps the route it was given (N-08) while the tile's
/// `caps.media_types` no longer include the sender's type. `master_enable`
/// still says receiving, and nothing will ever decode. So the row says
/// broken, and why.
///
/// A receiver that declares no media types takes any, as at patch time; a
/// sender that described no stream, or a source nobody can name, is not
/// judged. The same for large packets (N-20): a large-packet sender
/// patched to a receiver that has not said it takes them is broken, and
/// says so.
pub(crate) fn judge_broken(routing: &mut Routing) {
    struct Sent {
        node: String,
        id: String,
        media_type: Option<String>,
        max_udp: Option<u32>,
        name: String,
    }
    let sources: Vec<Sent> = routing
        .nodes
        .iter()
        .flat_map(|node| {
            node.devices.iter().flat_map(move |device| {
                device.sources.iter().map(move |source| Sent {
                    node: node.key.clone(),
                    id: source.id.clone(),
                    media_type: source.media_type.clone(),
                    max_udp: source.max_udp,
                    name: called(&node.label, &source.name),
                })
            })
        })
        .collect();
    for node in &mut routing.nodes {
        for device in &mut node.devices {
            for destination in &mut device.destinations {
                destination.broken = None;
                if !destination.receiving {
                    continue;
                }
                let (Some(from), Some(id)) = (&destination.source_node, &destination.source_id)
                else {
                    continue;
                };
                let Some(sent) = sources.iter().find(|s| &s.node == from && &s.id == id) else {
                    continue;
                };
                let name = &sent.name;
                if let Some(media_type) = &sent.media_type {
                    let takes = destination.media_types.is_empty()
                        || destination
                            .media_types
                            .iter()
                            .any(|declared| declared.eq_ignore_ascii_case(media_type));
                    if !takes {
                        destination.broken = Some(format!(
                            "{name} is {media_type}.\nThis receiver now takes {} only, so nothing \
                             here can decode it.\nThe route is kept. Unpatch it, or restart the \
                             receiver with {media_type}.",
                            destination.media_types.join(", ")
                        ));
                        continue;
                    }
                }
                // ADR 0035 decision 5, after the fact: its sender turned
                // large packets on while this receiver, which has not said
                // it takes them, was patched to it (a wall's output, say).
                let cap = destination
                    .max_udp
                    .unwrap_or(lunalux_nmos::STANDARD_UDP_SIZE_LIMIT);
                if is_large(sent.max_udp) && sent.max_udp.unwrap_or(0) > cap {
                    destination.broken = Some(format!(
                        "{name} sends large packets.\nThis receiver {}, so none of them \
                         arrive.\nThe route is kept. Unpatch it, or turn large packets off.",
                        takes_sentence(destination.max_udp)
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One read of a node by a poll that has never seen it (N-26) — what
    /// every pass was before the poll remembered anything.
    fn read_node_fresh(node: &DiscoveredNode, is_self: bool) -> NodeView {
        read_node(node, is_self, &mut NodeMemory::default(), false)
    }
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    use lunalux_nmos::discovery::ApiVersion;

    /// A whole NMOS node on loopback: IS-04 read side, IS-05 connection
    /// management, and a manifest at the address its senders publish.
    ///
    /// Two of these are what the cross-node test needs, and standing them
    /// up costs a thread each — which is why this is a unit test rather
    /// than something that waits for a bench day. What it cannot fake is
    /// the *discovery*, so the tests build a `DiscoveredNode` by hand,
    /// exactly as the browser would have.
    struct FakeNode {
        port: u16,
        running: Arc<AtomicBool>,
        state: Arc<Mutex<FakeState>>,
    }

    #[derive(Default)]
    struct FakeState {
        /// This node's own senders: (id, name, sending, group, port).
        ///
        /// A name with `/Audio` in it is an audio sender, and serves an
        /// audio-only transport file — exactly how the bench converter
        /// tells its nine senders apart. See [`sdp_for`].
        senders: Vec<(String, String, bool, String, u16)>,
        /// Senders that describe **both** essences in one transport file,
        /// by id, with the port the audio is on — LunaLux's own shape, and
        /// the one a converter's separate audio receiver has to be carved
        /// a description out of.
        paired_audio: Vec<(String, u16)>,
        /// Senders whose transport files share one SDP session, by id,
        /// with the session id — the OBS output's two senders (N-16).
        /// Every other sender's session is its own id.
        sessions: Vec<(String, String)>,
        /// Its receivers: (id, name).
        receivers: Vec<(String, String)>,
        /// What each receiver ended up listening to, by id.
        routed: Vec<(String, bool, Option<String>)>,
        /// Whether this node publishes a connection API at all. False is
        /// LunaLux's own shape until M6-04.
        routable: bool,
        label: String,
        /// How long to sit on every request before answering — a node
        /// slow to read, for R-29's regression test. Zero the rest of the
        /// time.
        delay: Duration,
        /// Each receiver PATCH's `activation` object, by receiver id, in
        /// the order they came (N-12's scheduled patch).
        activations: Vec<(String, serde_json::Value)>,
        /// Every sender PATCH, by sender id, in the order they came
        /// (N-21: one request per sender, never repeated).
        sender_patches: Vec<String>,
        /// Senders that refuse a PATCH, with the body they answer 400 —
        /// a wedged converter's answer.
        refusing: Vec<(String, String)>,
        /// Senders whose transport file declares `MAXUDP=8020` — large
        /// packets (ADR 0035), by id.
        jumbo: Vec<String>,
        /// Receivers that advertise a max_udp cap, by id (ADR 0035
        /// decision 4). Every other receiver says nothing: 1460.
        caps: Vec<(String, u32)>,
        /// Every request, `METHOD path`, in the order it came (N-26).
        requests: Vec<String>,
        /// Drops every connection unanswered — a converter whose control
        /// port has stopped answering (N-26).
        silent: bool,
    }

    const DEVICE: &str = "device-0";

    impl FakeNode {
        fn start(label: &str, state: FakeState) -> FakeNode {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let state = Arc::new(Mutex::new(FakeState {
                label: label.to_string(),
                ..state
            }));
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = Arc::clone(&running);
            let thread_state = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if !thread_running.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let mut buf = [0u8; 8192];
                    let Ok(n) = stream.read(&mut buf) else {
                        continue;
                    };
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut head = request.split_whitespace();
                    let method = head.next().unwrap_or_default().to_string();
                    let path = head.next().unwrap_or("/").to_string();
                    let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
                    {
                        let mut state = thread_state.lock().unwrap();
                        state.requests.push(format!("{method} {path}"));
                        if state.silent {
                            continue;
                        }
                    }
                    let (status, kind, answer) = respond(&method, &path, body, port, &thread_state);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {kind}\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        )
                        .as_bytes(),
                    );
                }
            });
            FakeNode {
                port,
                running,
                state,
            }
        }

        /// What the browser would have handed the controller for this node.
        fn discovered(&self, name: &str) -> DiscoveredNode {
            DiscoveredNode {
                name: name.to_string(),
                fullname: format!("{name}._nmos-node._tcp.local."),
                host: "127.0.0.1".into(),
                port: self.port,
                address: None,
                api_versions: vec![ApiVersion::new(1, 3)],
                api_proto: "http".into(),
                api_auth: false,
                counters: None,
                priority: None,
                interface_indices: vec![1],
                changes: 0,
            }
        }

        fn client(&self, label: &str) -> NmosClient<TcpTransport> {
            self.discovered(label)
                .client_with_timeout(Duration::from_secs(5))
                .unwrap()
                .called(label)
        }

        /// Whether this node's sender is switched on, as the box itself
        /// would answer.
        fn sending(&self, sender: &str) -> bool {
            let state = self.state.lock().unwrap();
            state
                .senders
                .iter()
                .any(|(id, _, on, _, _)| id == sender && *on)
        }

        fn routed(&self, receiver: &str) -> (bool, Option<String>) {
            let state = self.state.lock().unwrap();
            state
                .routed
                .iter()
                .find(|(id, _, _)| id == receiver)
                .map(|(_, on, group)| (*on, group.clone()))
                .unwrap_or((false, None))
        }

        /// The `activation` of every receiver PATCH `receiver` was sent.
        fn activations(&self, receiver: &str) -> Vec<serde_json::Value> {
            let state = self.state.lock().unwrap();
            state
                .activations
                .iter()
                .filter(|(id, _)| id == receiver)
                .map(|(_, activation)| activation.clone())
                .collect()
        }

        /// Switches a sender on or off behind the controller's back — a
        /// generator dying, or somebody else's panel (N-11).
        fn set_sending(&self, sender: &str, on: bool) {
            let mut state = self.state.lock().unwrap();
            for (id, _, sending, _, _) in &mut state.senders {
                if id == sender {
                    *sending = on;
                }
            }
        }

        /// Every sender PATCH this node was sent, by sender id.
        fn sender_patches(&self) -> Vec<String> {
            self.state.lock().unwrap().sender_patches.clone()
        }

        /// Makes every answer this node gives take `delay` — the node
        /// that is slow to read, in R-29's regression test.
        fn set_delay(&self, delay: Duration) {
            self.state.lock().unwrap().delay = delay;
        }
    }

    impl Drop for FakeNode {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
        }
    }

    fn sdp_for(group: &str, port: u16) -> String {
        session_sdp_for("1", group, port)
    }

    /// [`sdp_for`] in the SDP session `session` — the `o=` line's
    /// session id, which is what says two transport files are halves of
    /// one description (N-16).
    fn session_sdp_for(session: &str, group: &str, port: u16) -> String {
        format!(
            "v=0\r\no=- {session} 1 IN IP4 127.0.0.1\r\ns=fake\r\nt=0 0\r\n\
             m=video {port} RTP/AVP 96\r\nc=IN IP4 {group}/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
             exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
             a=mediaclk:direct=0\r\n"
        )
    }

    /// The `m=audio` half, on its own group and port. L24/48k/2 is
    /// 2110-30 conformance level A and what every LunaLux audio sender
    /// emits.
    fn audio_section(group: &str, port: u16) -> String {
        format!(
            "m=audio {port} RTP/AVP 97\r\nc=IN IP4 {group}/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\n"
        )
    }

    /// An audio-only transport file in the SDP session `session`, which is
    /// what a device with a separate audio sender serves.
    fn audio_session_sdp_for(session: &str, group: &str, port: u16) -> String {
        format!(
            "v=0\r\no=- {session} 1 IN IP4 127.0.0.1\r\ns=fake\r\nt=0 0\r\n{}",
            audio_section(group, port)
        )
    }

    /// Whether a fake resource named `name` carries sound: the converter's
    /// `SDI 1/Audio` spelling, or the OBS output's `<name> — audio`.
    fn is_audio(name: &str) -> bool {
        name.contains("/Audio") || name.ends_with("— audio")
    }

    fn respond(
        method: &str,
        path: &str,
        body: &str,
        port: u16,
        state: &Arc<Mutex<FakeState>>,
    ) -> (u16, &'static str, String) {
        let delay = state.lock().unwrap().delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let json = "application/json";
        if path.ends_with("/self") {
            let label = state.lock().unwrap().label.clone();
            return (200, json, format!(r#"{{"label":"{label}"}}"#));
        }
        if path.ends_with("/devices") {
            let controls = if state.lock().unwrap().routable {
                format!(
                    r#"[{{"type":"urn:x-nmos:control:sr-ctrl/v1.1",
                         "href":"http://127.0.0.1:{port}/x-nmos/connection/v1.1",
                         "authorization":false}}]"#
                )
            } else {
                "[]".to_string()
            };
            return (
                200,
                json,
                format!(r#"[{{"id":"{DEVICE}","label":"Box","controls":{controls}}}]"#),
            );
        }
        if path.ends_with("/senders") {
            let state = state.lock().unwrap();
            let listed = state
                .senders
                .iter()
                .map(|(id, name, sending, group, sender_port)| {
                    // As a real device does (N-26): `version` moves
                    // whenever the sender — or its transport file —
                    // changes. IS-04's subscription says it is
                    // *transmitting* (N-27): on, with nothing on its input
                    // (an empty group, below), reads false, as the bench
                    // converters' empty SDI inputs do.
                    let jumbo = state.jumbo.contains(id);
                    let active = *sending && !group.is_empty();
                    format!(
                        r#"{{"id":"{id}","description":"{name}","label":"{name}",
                             "device_id":"{DEVICE}","flow_id":"flow-{id}",
                             "version":"{}:{sender_port}:{group}:{jumbo}",
                             "subscription":{{"active":{active},"receiver_id":null}},
                             "manifest_href":"http://127.0.0.1:{port}/x-manifest/{id}.sdp"}}"#,
                        u8::from(*sending)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            return (200, json, format!("[{listed}]"));
        }
        // What each sender's flow carries — how a real node says which
        // essence a sender is, whatever it is called.
        if path.ends_with("/flows") {
            let listed = state
                .lock()
                .unwrap()
                .senders
                .iter()
                .map(|(id, name, _, _, _)| {
                    let format = if is_audio(name) { "audio" } else { "video" };
                    format!(r#"{{"id":"flow-{id}","format":"urn:x-nmos:format:{format}"}}"#)
                })
                .collect::<Vec<_>>()
                .join(",");
            return (200, json, format!("[{listed}]"));
        }
        if path.ends_with("/receivers") {
            let caps_of = state.lock().unwrap().caps.clone();
            let routed = state.lock().unwrap().routed.clone();
            let listed = state
                .lock()
                .unwrap()
                .receivers
                .iter()
                .map(|(id, name)| {
                    // As a real device does (N-26): `version` moves when the
                    // receiver is patched, and its subscription says on.
                    let (on, to) = routed
                        .iter()
                        .find(|(held, _, _)| held == id)
                        .map(|(_, on, to)| (*on, to.clone().unwrap_or_default()))
                        .unwrap_or((false, String::new()));
                    let format = if is_audio(name) {
                        "urn:x-nmos:format:audio"
                    } else {
                        "urn:x-nmos:format:video"
                    };
                    let caps = caps_of
                        .iter()
                        .find(|(held, _)| held == id)
                        .map(|(_, max)| {
                            format!(
                                r#","caps":{{"constraint_sets":[{{"{}":{{"maximum":{max}}}}}]}}"#,
                                lunalux_nmos::MAX_UDP_CAP
                            )
                        })
                        .unwrap_or_default();
                    format!(
                        r#"{{"id":"{id}","description":"{name}","label":"{name}",
                             "format":"{format}","device_id":"{DEVICE}",
                             "version":"{}:{to}",
                             "subscription":{{"active":{on},"sender_id":null}}{caps}}}"#,
                        u8::from(on)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            return (200, json, format!("[{listed}]"));
        }
        // The transport file, served only where the sender said it is.
        if let Some(id) = path
            .strip_prefix("/x-manifest/")
            .and_then(|rest| rest.strip_suffix(".sdp"))
        {
            let state = state.lock().unwrap();
            return match state
                .senders
                .iter()
                .find(|(sender, _, sending, _, _)| sender == id && *sending)
            {
                // An empty group is this fake's spelling of "switched on,
                // but there is nothing on its input" — the converter's own
                // answer for an SDI socket with no cable in it.
                Some((sender, name, _, group, port)) if !group.is_empty() => {
                    // Every sender its own session unless the test put two
                    // in one — the fake used to share one `o=` line across
                    // all of them, which N-16's rule would read as "all
                    // one source".
                    let session = state
                        .sessions
                        .iter()
                        .find(|(held, _)| held == sender)
                        .map(|(_, session)| session.clone())
                        .unwrap_or_else(|| sender.clone());
                    let body = if is_audio(name) {
                        audio_session_sdp_for(&session, group, *port)
                    } else {
                        match state
                            .paired_audio
                            .iter()
                            .find(|(paired, _)| paired == sender)
                        {
                            Some((_, audio_port)) => {
                                session_sdp_for(&session, group, *port)
                                    + &audio_section(group, *audio_port)
                            }
                            None => session_sdp_for(&session, group, *port),
                        }
                    };
                    let body = if state.jumbo.contains(sender) {
                        body.replacen("TP=2110TPN;", "TP=2110TPN; MAXUDP=8020;", 1)
                    } else {
                        body
                    };
                    (200, "application/sdp", body)
                }
                _ => (404, json, r#"{"code":404}"#.to_string()),
            };
        }
        if let Some(rest) = path.strip_prefix("/x-nmos/connection/v1.1/single/senders/") {
            let id = rest.split('/').next().unwrap_or_default().to_string();
            if method == "PATCH" {
                // The box accepts exactly this — `master_enable` with a
                // paired immediate activation — which is what M6-07's
                // "the architect drove it by hand" refers to.
                let parsed: serde_json::Value =
                    serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                {
                    let mut state = state.lock().unwrap();
                    state.sender_patches.push(id.clone());
                    // Anything but `master_enable` and the activation is
                    // a change to the sender nobody asked for (N-21).
                    let keys: Vec<&String> = parsed
                        .as_object()
                        .map(|object| object.keys().collect())
                        .unwrap_or_default();
                    assert!(
                        keys.iter()
                            .all(|key| *key == "master_enable" || *key == "activation"),
                        "a sender PATCH touched more than its switch: {keys:?}"
                    );
                    if let Some((_, refusal)) = state.refusing.iter().find(|(s, _)| *s == id) {
                        return (400, json, refusal.clone());
                    }
                }
                if let Some(enable) = parsed
                    .get("master_enable")
                    .and_then(serde_json::Value::as_bool)
                {
                    let mut state = state.lock().unwrap();
                    for (sender, _, on, _, _) in state.senders.iter_mut() {
                        if *sender == id {
                            *on = enable;
                        }
                    }
                }
                return (200, json, "{}".to_string());
            }
            let state = state.lock().unwrap();
            let sending = state
                .senders
                .iter()
                .any(|(sender, _, on, _, _)| *sender == id && *on);
            let routed = state
                .routed
                .iter()
                .find(|(_, on, _)| *on)
                .map(|(receiver, _, _)| format!("\"{receiver}\""))
                .unwrap_or_else(|| "null".to_string());
            return (
                200,
                json,
                format!(
                    r#"{{"master_enable":{sending},"receiver_id":{routed},
                        "transport_params":[{{}}]}}"#
                ),
            );
        }
        if let Some(rest) = path.strip_prefix("/x-nmos/connection/v1.1/single/receivers/") {
            let id = rest.split('/').next().unwrap_or_default().to_string();
            if method == "PATCH" {
                let parsed: serde_json::Value =
                    serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                let enable = parsed
                    .get("master_enable")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let group = parsed
                    .get("transport_file")
                    .and_then(|file| file.get("data"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|sdp| {
                        // The group a real box resolves is the one in the
                        // section it decodes — which for an audio receiver
                        // is the audio section, on its own group and port.
                        let parsed = lunalux_sdp::parse(sdp).ok()?;
                        let audio = lunalux_nmos::AudioStream::from_sdp(sdp, &parsed.description)
                            .and_then(|audio| audio.destination);
                        let video = lunalux_nmos::StreamFormat::from_sdp(sdp, &parsed.description)
                            .and_then(|video| video.destination);
                        let audio_receiver = state
                            .lock()
                            .unwrap()
                            .receivers
                            .iter()
                            .any(|(receiver, name)| receiver == &id && is_audio(name));
                        if audio_receiver { audio } else { video }
                            .map(|destination| destination.to_string())
                    });
                let mut state = state.lock().unwrap();
                let activation = parsed
                    .get("activation")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                state.activations.push((id.clone(), activation));
                state.routed.retain(|(routed, _, _)| routed != &id);
                let group = if enable {
                    group
                } else {
                    // Disconnecting leaves the params alone; only the
                    // enable moves. Same as the bench converter.
                    None
                };
                state.routed.push((id, enable, group));
                return (200, json, "{}".to_string());
            }
            let state = state.lock().unwrap();
            let (on, group) = state
                .routed
                .iter()
                .find(|(routed, _, _)| routed == &id)
                .map(|(_, on, group)| (*on, group.clone()))
                .unwrap_or((false, None));
            let (ip, port) = match group.as_deref().and_then(|g| g.split_once(':')) {
                Some((ip, port)) => (format!("\"{ip}\""), port.to_string()),
                None => ("null".to_string(), "\"auto\"".to_string()),
            };
            return (
                200,
                json,
                format!(
                    r#"{{"master_enable":{on},"transport_params":[
                        {{"multicast_ip":{ip},"destination_port":{port}}}]}}"#
                ),
            );
        }
        (200, json, "{}".to_string())
    }

    fn a_sender(id: &str, name: &str, sending: bool, group: &str, port: u16) -> FakeState {
        FakeState {
            senders: vec![(id.into(), name.into(), sending, group.into(), port)],
            routable: true,
            ..Default::default()
        }
    }

    /// ADR 0035 decision 5, end to end: a large-packet sender is refused
    /// to a converter (which says nothing, so takes 1460) in words naming
    /// both ends, and a sender this controller switched on for the route is
    /// switched off again; the same sender goes to a tile that advertised
    /// the extended limit.
    #[test]
    fn a_large_packet_sender_is_refused_to_a_receiver_that_has_not_said_it_takes_one() {
        let a = FakeNode::start(
            "the-brain",
            FakeState {
                jumbo: vec!["s1".into()],
                ..a_sender("s1", "Bars", false, "239.20.20.1", 6000)
            },
        );
        let converter = FakeNode::start(
            "BMD Unit A",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let wall = FakeNode::start(
            "prawnstar",
            FakeState {
                receivers: vec![("t1".into(), "Tile 1".into())],
                caps: vec![("t1".into(), 8960)],
                routable: true,
                ..Default::default()
            },
        );

        let why = patch_between(
            ("the-brain", &a.client("the-brain")),
            "s1",
            ("BMD Unit A", &converter.client("BMD Unit A")),
            "r1",
            None,
        )
        .expect_err("a converter cannot take large packets");
        assert!(
            why.contains("BMD Unit A · SDI 1 takes standard-size packets only."),
            "{why}"
        );
        assert!(
            why.contains("the-brain · Bars sends large packets."),
            "{why}"
        );
        assert!(!converter.routed("r1").0, "nothing was patched");
        assert!(!a.sending("s1"), "the sender was left as it was found");

        let patched = patch_between(
            ("the-brain", &a.client("the-brain")),
            "s1",
            ("prawnstar", &wall.client("prawnstar")),
            "t1",
            None,
        )
        .expect("a tile that takes 8960 takes large packets");
        assert!(patched.started_sender);
        assert_eq!(wall.routed("t1"), (true, Some("239.20.20.1:6000".into())));

        // Now sending, it is refused before anything is switched: the
        // description is read first.
        let why = patch_between(
            ("the-brain", &a.client("the-brain")),
            "s1",
            ("BMD Unit A", &converter.client("BMD Unit A")),
            "r1",
            None,
        )
        .expect_err("still refused");
        assert!(why.contains("sends large packets"), "{why}");
        assert!(
            a.sending("s1"),
            "a sender a tile is watching is not touched"
        );
    }

    /// The Connections list says which sources send large packets and what
    /// each receiver takes, read off the nodes themselves.
    #[test]
    fn the_list_carries_each_senders_maxudp_and_each_receivers_cap() {
        let a = FakeNode::start(
            "the-brain",
            FakeState {
                jumbo: vec!["s1".into()],
                receivers: vec![
                    ("r1".into(), "Tile 1".into()),
                    ("r2".into(), "Tile 2".into()),
                ],
                caps: vec![("r1".into(), 8960)],
                ..a_sender("s1", "Bars", true, "239.20.20.1", 6000)
            },
        );
        let view = read_node_fresh(&a.discovered("the-brain"), false);
        let device = &view.devices[0];
        assert_eq!(device.sources[0].max_udp, Some(8020));
        assert!(is_large(device.sources[0].max_udp));
        let caps: Vec<_> = device
            .destinations
            .iter()
            .map(|d| (d.name.as_str(), d.max_udp))
            .collect();
        assert_eq!(caps, [("Tile 1", Some(8960)), ("Tile 2", None)]);
    }

    /// The case the sprint exists for: a sender on node A onto a receiver
    /// on node B, with nothing typed — both ends are ids the panel read out
    /// of the list, and the address of the stream came from the sender's
    /// own manifest.
    #[test]
    fn a_sender_on_one_node_is_patched_onto_a_receiver_on_another() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert!(
            patched
                .message
                .starts_with("Patched Pattern Mac · Demo to Converter · SDI 1."),
            "{}",
            patched.message
        );
        assert!(
            patched.message.contains("239.20.20.1:6000"),
            "{}",
            patched.message
        );
        assert!(
            !patched.started_sender,
            "a sender that was already sending was not started by this controller"
        );
        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));

        // And back off again, confirmed from the device rather than assumed.
        let message = unpatch_on(("Converter", &b.client("Converter")), "r1").unwrap();
        assert_eq!(message, "Unpatched Converter · SDI 1.");
        assert!(!b.routed("r1").0);
    }

    /// NMOS-FIX-01, the headline: a LunaLux source publishes one
    /// transport file carrying both essences, and a converter takes its
    /// essences apart — `SDI 1` for the picture, `SDI 1/Audio` for the
    /// sound. The picture went through and the sound never did, silently,
    /// because nothing ever patched the second receiver.
    #[test]
    fn audio_follows_the_video_onto_a_box_that_takes_its_essences_apart() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Sync test".into(),
                    true,
                    "239.20.20.1".into(),
                    6000,
                )],
                paired_audio: vec![("s1".into(), 6002)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));
        assert_eq!(
            b.routed("r1a"),
            (true, Some("239.20.20.1:6002".into())),
            "the audio receiver is pointed at the audio, on its own port"
        );
        assert!(
            patched
                .message
                .contains("audio followed to Converter · SDI 1/Audio"),
            "{}",
            patched.message
        );
        let audio = patched.audio.expect("the audio leg is remembered");
        assert_eq!(audio.receiver_id, "r1a");
        assert_eq!(
            audio.sender_id, "s1",
            "one sender carried both essences, so it is the one to settle"
        );
        assert!(!audio.started_sender);
    }

    /// N-12: "Patch at hh:mm:ss". The sender starts now — the stream must
    /// be on the wire at the moment — and the receiver and its audio leg
    /// are staged with one scheduled absolute activation, the moment in
    /// TAI. Nothing is read back as confirmation: the box has not switched
    /// yet.
    #[test]
    fn a_scheduled_patch_starts_the_sender_now_and_stages_both_legs_for_the_moment() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Sync test".into(),
                    false,
                    "239.20.20.1".into(),
                    6000,
                )],
                paired_audio: vec![("s1".into(), 6002)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let when = Activation::at_unix_ms(1_790_596_800_000);

        let patched = patch_offering(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
            None,
            true,
            &[],
            &when,
        )
        .expect("the patch must be staged");

        assert!(a.sending("s1"), "the sender starts now");
        assert!(patched.started_sender);
        for receiver in ["r1", "r1a"] {
            let activations = b.activations(receiver);
            assert_eq!(activations.len(), 1, "{receiver}: {activations:?}");
            assert_eq!(activations[0]["mode"], "activate_scheduled_absolute");
            assert_eq!(activations[0]["requested_time"], "1790596837:0");
        }
        assert!(
            patched
                .message
                .contains("Scheduled Pattern Mac · Sync test to Converter · SDI 1"),
            "{}",
            patched.message
        );
        assert!(
            patched.message.contains("at the same moment"),
            "{}",
            patched.message
        );
        assert!(patched.audio.is_some(), "the audio leg is remembered");
    }

    /// UI-06: a video engineer's copy of the page routes pictures only.
    /// The same patch as above with `follow_audio: false` moves the picture
    /// and leaves the converter's audio receiver exactly where the audio
    /// engineer put it.
    #[test]
    fn a_pictures_only_patch_leaves_the_audio_where_it_was() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Sync test".into(),
                    true,
                    "239.20.20.1".into(),
                    6000,
                )],
                paired_audio: vec![("s1".into(), 6002)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_offering(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
            None,
            false,
            &[],
            &Activation::Immediate,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));
        assert!(!b.routed("r1a").0, "the audio receiver was not touched");
        assert!(patched.audio.is_none());
        assert!(
            !patched.message.contains("audio"),
            "nothing is said about a sound nobody asked to move: {}",
            patched.message
        );
    }

    /// UI-07, Apply's routes first: the receivers are handed a file the
    /// sender is not sending yet — the new raster, now with 16 channels of
    /// sound — and the sender is left off, because Apply starts it itself
    /// once every receiver has the file. The audio still follows, from the
    /// offered file.
    #[test]
    fn an_offered_file_is_patched_as_given_and_never_starts_the_sender() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Pattern 1".into(),
                    false,
                    "239.20.20.1".into(),
                    6000,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let offered = "v=0\r\no=- 7 1 IN IP4 10.0.0.100\r\ns=Pattern 1\r\nt=0 0\r\n\
            m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.30.30.1/64\r\n\
            a=rtpmap:96 raw/90000\r\n\
            a=fmtp:96 sampling=YCbCr-4:2:2;width=1280;height=720;exactframerate=60;depth=10;\
            colorimetry=BT709;PM=2110GPM;SSN=ST2110-20:2017;TP=2110TPW\r\n\
            a=mediaclk:direct=0\r\n\
            m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.30.30.1/64\r\n\
            a=rtpmap:97 L24/48000/16\r\na=ptime:0.125\r\na=mediaclk:direct=0\r\n";

        let patched = patch_offering(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
            Some(offered),
            true,
            &[],
            &Activation::Immediate,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.30.30.1:5004".into())));
        assert_eq!(
            b.routed("r1a"),
            (true, Some("239.30.30.1:5006".into())),
            "the audio receiver takes the sound from the offered file"
        );
        assert!(!a.sending("s1"), "Apply starts the sender, not the patch");
        assert!(!patched.started_sender);
        assert!(patched.audio.is_some_and(|audio| !audio.started_sender));
    }

    /// The other source shape: a box that routes its essences
    /// independently has an audio *sender* of its own, switched off the
    /// way an idle converter output is. Routing starts it, exactly as
    /// M6-07 starts the video one.
    #[test]
    fn an_audio_sender_of_its_own_is_started_and_routed_beside_the_picture() {
        let a = FakeNode::start(
            "Converter A",
            FakeState {
                senders: vec![
                    (
                        "s1".into(),
                        "SDI 1".into(),
                        true,
                        "239.10.10.1".into(),
                        5004,
                    ),
                    (
                        "s1a".into(),
                        "SDI 1/Audio".into(),
                        false,
                        "239.10.10.1".into(),
                        5006,
                    ),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter B",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Converter A", &a.client("Converter A")),
            "s1",
            ("Converter B", &b.client("Converter B")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert!(a.sending("s1a"), "the audio output was switched on for it");
        assert_eq!(b.routed("r1a"), (true, Some("239.10.10.1:5006".into())));
        let audio = patched.audio.expect("the audio leg is remembered");
        assert_eq!(audio.sender_id, "s1a");
        assert!(
            audio.started_sender,
            "this controller started it, so an unpatch may switch it off again"
        );
    }

    /// The case that must not change: a LunaLux viewer is **one** receiver
    /// and takes both essences in one transport file. Nothing follows
    /// anything, one patch is made, and the sentence says nothing about
    /// audio — there is no second thing to say.
    #[test]
    fn a_destination_with_one_receiver_for_both_essences_is_patched_once() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Sync test".into(),
                    true,
                    "239.20.20.1".into(),
                    6000,
                )],
                paired_audio: vec![("s1".into(), 6002)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));
        assert!(patched.audio.is_none());
        assert!(
            !patched.message.to_ascii_lowercase().contains("audio"),
            "there is nothing to say about audio here: {}",
            patched.message
        );
    }

    /// A destination that *does* take audio separately, fed from a source
    /// that has none: the picture goes through and the operator is told
    /// why the VU meters are not moving, which is the whole complaint this
    /// brief started from.
    #[test]
    fn a_source_with_no_sound_patches_the_picture_and_says_so() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Bars", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));
        assert_eq!(b.routed("r1a"), (false, None));
        assert!(patched.audio.is_none());
        assert!(
            patched
                .message
                .contains("has no audio on that output to send it"),
            "{}",
            patched.message
        );
    }

    /// A LunaLux node hangs **every** sender off one device — two pattern
    /// rows, an OBS output, whatever else is running — so "there is one
    /// audio sender on this device" is true there and says nothing about
    /// whose audio it is. Patching a pattern row to a converter must
    /// carry that row's own sound, never the sound of whatever else this
    /// machine happens to be sending.
    #[test]
    fn a_stranger_on_the_same_device_is_never_taken_for_this_sources_audio() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![
                    (
                        "s1".into(),
                        "Pattern 1".into(),
                        true,
                        "239.20.20.1".into(),
                        6000,
                    ),
                    (
                        "s2".into(),
                        "Pattern 2".into(),
                        true,
                        "239.20.20.2".into(),
                        6000,
                    ),
                    (
                        "obs".into(),
                        "OBS — audio".into(),
                        true,
                        "239.20.20.9".into(),
                        6100,
                    ),
                ],
                // Pattern 1 carries its own beeps, the way `sync-test`
                // does; the stranger is a separate sender entirely.
                paired_audio: vec![("s1".into(), 6002)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        let audio = patched.audio.expect("its own audio still follows");
        assert_eq!(
            audio.sender_id, "s1",
            "the sound is the one in this source's own transport file"
        );
        assert_eq!(
            b.routed("r1a"),
            (true, Some("239.20.20.1:6002".into())),
            "and never the stranger's group"
        );
    }

    /// One gesture made the route, so one gesture undoes it: unpatching
    /// the picture takes the sound down with it, and switches off the
    /// audio sender this controller started to make it — the same
    /// leave-as-found care M6-07 wrote for the video half, applied to a
    /// leg the operator never had to ask for.
    #[test]
    fn unpatching_the_picture_takes_its_sound_down_with_it() {
        let a = FakeNode::start(
            "Converter A",
            FakeState {
                senders: vec![
                    (
                        "s1".into(),
                        "SDI 1".into(),
                        false,
                        "239.10.10.1".into(),
                        5004,
                    ),
                    (
                        "s1a".into(),
                        "SDI 1/Audio".into(),
                        false,
                        "239.10.10.1".into(),
                        5006,
                    ),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter B",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );

        connections
            .patch(
                "a",
                "s1",
                "b",
                "r1",
                &LocalMedia {
                    usable: true,
                    reason: None,
                },
                true,
            )
            .expect("the patch must go through");
        assert!(a.sending("s1") && a.sending("s1a"));
        assert!(b.routed("r1").0 && b.routed("r1a").0);

        let said = connections.unpatch("b", "r1").expect("the unpatch works");

        assert!(!b.routed("r1").0, "the picture is off");
        assert!(!b.routed("r1a").0, "and so is the sound: {said}");
        assert!(
            !a.sending("s1") && !a.sending("s1a"),
            "both senders this controller started are switched off again: {said}"
        );
        assert!(said.contains("SDI 1/Audio"), "{said}");
    }

    /// N-11, the bench-day finding: a destination that is patched, and
    /// whose source has stopped, says **no signal** rather than
    /// "receiving". Patched means told to listen; it is not frames.
    #[test]
    fn a_patched_destination_whose_source_stops_has_no_signal() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Pattern 1".into(),
                    true,
                    "239.10.10.1".into(),
                    5004,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        connections
            .patch(
                "a",
                "s1",
                "b",
                "r1",
                &LocalMedia {
                    usable: true,
                    reason: None,
                },
                true,
            )
            .expect("the patch must go through");

        let signal = |connections: &Connections| {
            let routing = connections.routing();
            let node = routing.nodes.iter().find(|n| n.key == "b").unwrap();
            node.devices[0].destinations[0].signal
        };
        connections.refresh_now();
        wait_until(
            || signal(&connections) == Some(true),
            Duration::from_secs(5),
        );

        // The generator dies. The receiver is still patched.
        a.set_sending("s1", false);
        connections.refresh_now();
        wait_until(
            || signal(&connections) == Some(false),
            Duration::from_secs(5),
        );
        let routing = connections.routing();
        let source = &routing.nodes.iter().find(|n| n.key == "a").unwrap().devices[0].sources[0];
        assert_eq!(source.sending, Some(false), "and the source reads as idle");
        let destination =
            &routing.nodes.iter().find(|n| n.key == "b").unwrap().devices[0].destinations[0];
        assert!(destination.receiving, "still patched");
    }

    /// Only what can be accounted for is judged: a destination that is not
    /// patched has nothing to lose, and one patched to a stream nobody on
    /// this network describes may be fed from outside NMOS.
    #[test]
    fn signal_is_judged_only_where_a_source_can_say() {
        let mut routing = routing_with_an_unattributed_receiver();
        attribute_sources(&mut routing);
        judge_signal(&mut routing);
        assert_eq!(
            routing.nodes[1].devices[0].destinations[0].signal, None,
            "patched to something no source here describes: not judged"
        );

        routing.nodes[1].devices[0].destinations[0].receiving = false;
        judge_signal(&mut routing);
        assert_eq!(routing.nodes[1].devices[0].destinations[0].signal, None);
    }

    /// N-13: this machine's own destination, patched to its own source
    /// that *says* it is sending, reads **no signal** when its receiver
    /// reports no frames — the network fault N-11 could not see — and says
    /// which end judged it. A report too young to say leaves the sender's
    /// word; another machine's destination is not judged from a report
    /// this machine does not have.
    #[test]
    fn a_receivers_own_report_outranks_its_senders_word() {
        use lunalux_node_service::ReceiverReport;

        let destination = |id: &str| DestinationView {
            id: id.into(),
            name: id.into(),
            also_called: None,
            essence: "video".into(),
            receiving: true,
            listening_to: None,
            source: Some("Pattern Mac · Demo".into()),
            source_node: Some("a".into()),
            source_id: Some("s1".into()),
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: None,
        };
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[0].devices[0].destinations = vec![
            destination("viewer"),
            destination("joining"),
            destination("short"),
            destination("never"),
        ];
        routing.nodes[1].devices[0].destinations = vec![destination("remote")];

        let getting_nothing = ReceiverReport {
            listening: Some(Duration::from_secs(20)),
            last_frame_age: Some(Duration::from_millis(2_500)),
            ..ReceiverReport::NOT_LISTENING
        };
        let just_joined = ReceiverReport {
            listening: Some(Duration::from_millis(300)),
            ..ReceiverReport::NOT_LISTENING
        };
        // MV-16: frames arriving, and every one smaller than described.
        let smaller = ReceiverReport {
            listening: Some(Duration::from_secs(20)),
            last_frame_age: Some(Duration::from_millis(16)),
            raster_mismatch: Some((1280, 720)),
            ..ReceiverReport::NOT_LISTENING
        };
        // R-50: joined, and not one packet since.
        let never = ReceiverReport {
            listening: Some(Duration::from_secs(3)),
            nothing_arrived: true,
            two_senders: None,
            ..ReceiverReport::NOT_LISTENING
        };
        let reports = HashMap::from([
            ("viewer".to_string(), getting_nothing),
            ("joining".to_string(), just_joined),
            ("short".to_string(), smaller),
            ("never".to_string(), never),
            ("remote".to_string(), getting_nothing),
        ]);
        judge_from_receivers(&mut routing, &reports);
        judge_signal(&mut routing);

        let own = &routing.nodes[0].devices[0].destinations;
        assert_eq!(own[0].signal, Some(false), "frames stopped: no signal");
        assert_eq!(own[0].signal_by, Some(SignalBy::Receiver));
        assert_eq!(
            own[1].signal,
            Some(true),
            "too early to say: the sender's word"
        );
        assert_eq!(own[1].signal_by, Some(SignalBy::Sender));
        assert_eq!(own[0].signal_reason, None, "nothing arriving needs no why");
        assert_eq!(
            own[2].signal,
            Some(false),
            "smaller than described: no signal"
        );
        assert_eq!(
            own[2].signal_reason.as_deref(),
            Some("The stream is sending 1280x720, smaller than its description. Re-route it.")
        );
        assert_eq!(own[3].signal, Some(false), "nothing since the join");
        assert_eq!(
            own[3].signal_reason.as_deref(),
            Some("Joined, nothing arriving.")
        );
        let remote = &routing.nodes[1].devices[0].destinations[0];
        assert_eq!(
            remote.signal_by,
            Some(SignalBy::Sender),
            "not this machine's"
        );

        // Unpatched: nothing to judge, whatever was said before.
        routing.nodes[0].devices[0].destinations[0].receiving = false;
        routing.nodes[0].devices[0].destinations[2].receiving = false;
        judge_signal(&mut routing);
        let own = &routing.nodes[0].devices[0].destinations[0];
        assert_eq!((own.signal, own.signal_by), (None, None));
        assert_eq!(
            routing.nodes[0].devices[0].destinations[2].signal_reason,
            None
        );
    }

    /// N-12 (MV-07): a wall restarted without its codec keeps its route
    /// (N-08), and its tile no longer lists the sender's type. The row
    /// reads broken, with the reason, not receiving. A receiver that lists
    /// the type, or declares nothing, is not broken; unpatched is not.
    #[test]
    fn a_route_the_receiver_can_no_longer_decode_reads_broken() {
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[0].devices[0].sources[0].media_type = Some("video/pyrowave".into());
        {
            let tile = &mut routing.nodes[1].devices[0].destinations[0];
            tile.source_node = Some("a".into());
            tile.source_id = Some("s1".into());
            tile.media_types = vec!["video/raw".into()];
        }
        judge_signal(&mut routing);
        let tile = &routing.nodes[1].devices[0].destinations[0];
        let why = tile.broken.as_deref().expect("the route is broken");
        assert!(
            why.contains("Pattern Mac · Demo is video/pyrowave"),
            "{why}"
        );
        assert!(why.contains("video/raw only"), "{why}");

        routing.nodes[1].devices[0].destinations[0].media_types =
            vec!["video/raw".into(), "video/pyrowave".into()];
        judge_signal(&mut routing);
        assert_eq!(routing.nodes[1].devices[0].destinations[0].broken, None);

        routing.nodes[1].devices[0].destinations[0].media_types = Vec::new();
        judge_signal(&mut routing);
        assert_eq!(routing.nodes[1].devices[0].destinations[0].broken, None);

        routing.nodes[1].devices[0].destinations[0].media_types = vec!["video/raw".into()];
        routing.nodes[1].devices[0].destinations[0].receiving = false;
        judge_signal(&mut routing);
        assert_eq!(routing.nodes[1].devices[0].destinations[0].broken, None);
    }

    /// N-14: an audio row (OBS's `<uuid>-audio`, N-10) is judged from its
    /// own report exactly like a video one — `judge_from_receivers` matches
    /// by destination id alone and never looks at `essence`, so nothing
    /// here needed to change for audio rows to start being judged the
    /// moment their receivers start reporting.
    #[test]
    fn an_audio_destination_is_judged_from_its_receivers_report_too() {
        use lunalux_node_service::ReceiverReport;

        let destination = DestinationView {
            id: "obs-source-audio".into(),
            name: "Cam 1/Audio".into(),
            also_called: None,
            essence: "audio".into(),
            receiving: true,
            listening_to: None,
            source: Some("Cam 1/Audio".into()),
            source_node: Some("a".into()),
            source_id: Some("s1-audio".into()),
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: None,
        };
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[0].devices[0].destinations = vec![destination];

        let no_packets = ReceiverReport {
            listening: Some(Duration::from_secs(5)),
            last_frame_age: Some(Duration::from_millis(2_100)),
            ..ReceiverReport::NOT_LISTENING
        };
        let reports = HashMap::from([("obs-source-audio".to_string(), no_packets)]);
        judge_from_receivers(&mut routing, &reports);
        judge_signal(&mut routing);

        let own = &routing.nodes[0].devices[0].destinations[0];
        assert_eq!(own.signal, Some(false), "no packet for 2s+: no signal");
        assert_eq!(own.signal_by, Some(SignalBy::Receiver));
    }

    /// The device's own grouping is what pairs the essences, ahead of
    /// anything read off a name — BCP-002-01 exists to answer exactly this
    /// question and the bench converter tags every resource with it.
    /// OBS-10: the controller refuses a route to a receiver whose caps say
    /// it cannot decode the stream — in words that name both ends and what
    /// to do — and does not judge one that declared nothing.
    #[test]
    fn a_compressed_flow_is_refused_to_a_receiver_that_cannot_decode_it() {
        let converter = lunalux_nmos::Receiver {
            id: "r".into(),
            description: "SDI 1".into(),
            label: String::new(),
            essence: Essence::Video,
            device_id: "dev".into(),
            group: None,
            media_types: vec!["video/raw".into()],
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        let why = cannot_decode(
            &converter,
            "video/pyrowave",
            "OBS Program",
            "prawnstar",
            "BMD_Unit_A",
        )
        .expect_err("a converter cannot decode PyroWave");
        assert!(
            why.contains("BMD_Unit_A · SDI 1 takes video/raw only"),
            "{why}"
        );
        assert!(
            why.contains("prawnstar · OBS Program is video/pyrowave"),
            "{why}"
        );
        assert!(cannot_decode(&converter, "video/raw", "x", "a", "b").is_ok());
        let silent = lunalux_nmos::Receiver {
            media_types: Vec::new(),
            ..converter
        };
        assert!(cannot_decode(&silent, "video/pyrowave", "x", "a", "b").is_ok());
    }

    #[test]
    fn the_audio_that_follows_is_found_by_the_devices_own_grouping_first() {
        let receiver =
            |id: &str, name: &str, essence, group: Option<&str>| lunalux_nmos::Receiver {
                id: id.into(),
                description: name.into(),
                label: name.into(),
                essence,
                device_id: "dev".into(),
                group: group.map(|g| lunalux_nmos::GroupHint {
                    group: g.to_string(),
                    role: String::new(),
                }),
                media_types: Vec::new(),
                max_udp: None,
                version: String::new(),
                subscription_active: false,
            };
        // Two channels on one device, named so that a name-only reading
        // would have a choice to get wrong, and grouped so that the
        // device's own answer does not.
        let all = vec![
            receiver("r1", "SDI 1", Essence::Video, Some("Receive0")),
            receiver("r2a", "SDI 2/Audio", Essence::Audio, Some("Receive1")),
            receiver("r1a", "SDI 1/Audio", Essence::Audio, Some("Receive0")),
        ];
        assert_eq!(
            companion(&all, &all[0], Essence::Audio).map(|r| r.id.as_str()),
            Some("r1a")
        );

        // With no grouping published, the channel name carries it.
        let untagged: Vec<_> = all
            .iter()
            .cloned()
            .map(|mut r| {
                r.group = None;
                r
            })
            .collect();
        assert_eq!(
            companion(&untagged, &untagged[0], Essence::Audio).map(|r| r.id.as_str()),
            Some("r1a")
        );

        // And with neither, two candidates on one device is an ambiguity
        // to refuse rather than a coin to toss: sound on the wrong input
        // is worse than sound on none.
        let renamed: Vec<_> = untagged
            .iter()
            .cloned()
            .map(|mut r| {
                r.description = format!("channel {}", r.id);
                r.label = r.description.clone();
                r
            })
            .collect();
        assert_eq!(companion(&renamed, &renamed[0], Essence::Audio), None);
    }

    /// N-10: an OBS source registers its sound as `<name>/Audio`, the
    /// converter's own shape, on the one device a LunaLux node hangs every
    /// receiver off. Several sources and Bench's viewer slots share that
    /// device, so the name is the only thing that can pair them — and it
    /// must pair each picture with its own sound and a slot with none.
    #[test]
    fn an_obs_sources_sound_follows_its_own_picture_on_a_shared_device() {
        let receiver = |id: &str, name: &str, description: &str, essence| lunalux_nmos::Receiver {
            id: id.into(),
            description: description.into(),
            label: name.into(),
            essence,
            device_id: "machine".into(),
            group: None,
            media_types: Vec::new(),
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        let slot = "A viewer window on this machine.";
        let all = vec![
            receiver("v1", "Rack.viewer.Left", slot, Essence::Video),
            receiver("c1", "Cam 1", "Cam 1", Essence::Video),
            receiver("c2a", "Cam 2/Audio", "Cam 2/Audio", Essence::Audio),
            receiver("c2", "Cam 2", "Cam 2", Essence::Video),
            receiver("c1a", "Cam 1/Audio", "Cam 1/Audio", Essence::Audio),
        ];
        let follows =
            |anchor: usize| companion(&all, &all[anchor], Essence::Audio).map(|r| r.id.as_str());
        assert_eq!(follows(1), Some("c1a"));
        assert_eq!(follows(3), Some("c2a"));
        assert_eq!(follows(0), None, "a viewer slot has no sound to carry");
    }

    /// MV-11: a wall's tiles register their sound as `<tile>/Audio` on the
    /// one device a LunaLux node hangs every receiver off, beside Viewer's
    /// windows and the OBS source's. Each tile's picture is described by its
    /// own name, so each finds its own sound — and two walls' tiles of the
    /// same name do not find each other's.
    #[test]
    fn a_wall_tiles_sound_follows_its_own_picture() {
        let receiver = |id: &str, label: &str, description: &str, essence| lunalux_nmos::Receiver {
            id: id.into(),
            description: description.into(),
            label: label.into(),
            essence,
            device_id: "machine".into(),
            group: None,
            media_types: Vec::new(),
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        let tile = |wall: &str, name: &str| {
            format!("A tile of the LunaLux multiviewer on this machine ({wall}): {name}")
        };
        let all = vec![
            receiver(
                "t1",
                "multiview.Tile 1",
                &tile("Multiview 1", "Tile 1"),
                Essence::Video,
            ),
            receiver(
                "t2",
                "multiview.Tile 2",
                &tile("Multiview 1", "Tile 2"),
                Essence::Video,
            ),
            receiver(
                "t2a",
                "multiview.Tile 2/Audio",
                &format!("{}/Audio", tile("Multiview 1", "Tile 2")),
                Essence::Audio,
            ),
            receiver(
                "t1a",
                "multiview.Tile 1/Audio",
                &format!("{}/Audio", tile("Multiview 1", "Tile 1")),
                Essence::Audio,
            ),
            receiver(
                "w1",
                "multiview2.Tile 1",
                &tile("Multiview 2", "Tile 1"),
                Essence::Video,
            ),
            receiver("c1a", "Cam 1/Audio", "Cam 1/Audio", Essence::Audio),
        ];
        let follows =
            |anchor: usize| companion(&all, &all[anchor], Essence::Audio).map(|r| r.id.as_str());
        assert_eq!(follows(0), Some("t1a"));
        assert_eq!(follows(1), Some("t2a"));
        assert_eq!(follows(4), None, "wall 2's Tile 1 is not wall 1's");
    }

    /// N-16: the three pair shapes the bench has, each finding its own
    /// sound by what the source says rather than by how it is spelled.
    ///
    /// - **Converter**: a video and an audio sender per SDI channel, tagged
    ///   with the channel's `grouphint`.
    /// - **Pattern**: one sender whose transport file carries both.
    /// - **OBS output**: two senders, `<name> — video` and `<name> — audio`,
    ///   untagged, described by two different sentences, on the device
    ///   every sender on that machine shares — paired only by the SDP
    ///   session their two transport files are cut from.
    #[test]
    fn every_pair_shape_on_the_bench_finds_its_own_sound() {
        let sender = |id: &str,
                      label: &str,
                      description: &str,
                      essence,
                      device: &str,
                      group: Option<&str>| lunalux_nmos::Sender {
            id: id.into(),
            description: description.into(),
            label: label.into(),
            essence,
            device_id: device.into(),
            group: group.map(|g| lunalux_nmos::GroupHint {
                group: g.to_string(),
                role: String::new(),
            }),
            manifest_href: String::new(),
            version: String::new(),
            subscription_active: false,
        };
        let found =
            |all: &[lunalux_nmos::Sender], anchor: usize, sdp: &str, files: &[(&str, String)]| {
                sound_of(all, &all[anchor], sdp, |other| {
                    files
                        .iter()
                        .find(|(id, _)| *id == other.id)
                        .map(|(_, sdp)| sdp.clone())
                })
                .map(|s| s.id.clone())
            };

        // Converter: the channel's grouping, even where every file on the
        // box happened to share one origin line.
        let converter = vec![
            sender("s1", "SDI 1", "SDI 1", Essence::Video, "ch1", Some("Send0")),
            sender(
                "s2a",
                "SDI 2",
                "SDI 2/Audio",
                Essence::Audio,
                "ch2",
                Some("Send1"),
            ),
            sender(
                "s1a",
                "SDI 1",
                "SDI 1/Audio",
                Essence::Audio,
                "ch1",
                Some("Send0"),
            ),
        ];
        let box_files = [
            ("s1a", audio_session_sdp_for("1", "239.10.10.1", 5006)),
            ("s2a", audio_session_sdp_for("1", "239.10.10.2", 5006)),
        ];
        assert_eq!(
            found(
                &converter,
                0,
                &session_sdp_for("1", "239.10.10.1", 5004),
                &box_files
            ),
            Some("s1a".into()),
            "converter"
        );

        // Pattern: its own file carries the sound, and a stranger's audio
        // on the same device — the OBS output's — is never preferred.
        let machine = vec![
            sender(
                "p1",
                "Pattern 1",
                "LunaLux test pattern",
                Essence::Video,
                "m",
                None,
            ),
            sender(
                "p2",
                "Pattern 2",
                "LunaLux test pattern",
                Essence::Video,
                "m",
                None,
            ),
            sender(
                "obs-v",
                "Prawnstar OBS — video",
                "What OBS is showing on this machine, as ST 2110-20",
                Essence::Video,
                "m",
                None,
            ),
            sender(
                "obs-a",
                "Prawnstar OBS — audio",
                "What OBS is playing on this machine, as ST 2110-30",
                Essence::Audio,
                "m",
                None,
            ),
            sender(
                "wall-a",
                "Wall — audio",
                "The wall's sound",
                Essence::Audio,
                "m",
                None,
            ),
        ];
        let obs_files = [
            (
                "obs-a",
                audio_session_sdp_for("524605692", "239.20.20.5", 5006),
            ),
            ("wall-a", audio_session_sdp_for("99", "239.20.20.9", 5006)),
        ];
        let with_tone =
            session_sdp_for("p1", "239.20.20.1", 5004) + &audio_section("239.20.20.1", 5006);
        assert_eq!(
            found(&machine, 0, &with_tone, &obs_files),
            Some("p1".into()),
            "pattern"
        );
        assert_eq!(
            found(
                &machine,
                1,
                &session_sdp_for("p2", "239.20.20.2", 5004),
                &obs_files
            ),
            None,
            "a pattern without tone has no sound, and borrows nobody's"
        );

        // OBS output: the session its two files share.
        let obs_video = session_sdp_for("524605692", "239.20.20.5", 5004);
        assert_eq!(
            found(&machine, 2, &obs_video, &obs_files),
            Some("obs-a".into()),
            "OBS output"
        );
        // Without the session there is nothing else to go on — which is
        // the bench day of 2026-09-27 exactly.
        assert_eq!(found(&machine, 2, &obs_video, &[]), None);
    }

    /// N-16: the session rule refuses what it cannot tell apart — two audio
    /// senders in the picture's session is ambiguity — and never reaches
    /// across to another device, whatever its files say.
    #[test]
    fn a_shared_session_pairs_only_one_audio_sender_on_the_same_device() {
        let sender = |id: &str, essence, device: &str| lunalux_nmos::Sender {
            id: id.into(),
            description: id.into(),
            label: id.into(),
            essence,
            device_id: device.into(),
            group: None,
            manifest_href: String::new(),
            version: String::new(),
            subscription_active: false,
        };
        let video = session_sdp_for("7", "239.1.1.1", 5004);
        let same = audio_session_sdp_for("7", "239.1.1.1", 5006);
        let all = vec![
            sender("v", Essence::Video, "d"),
            sender("a1", Essence::Audio, "d"),
            sender("a2", Essence::Audio, "d"),
            sender("far", Essence::Audio, "other"),
        ];
        let only = |ids: &'static [&'static str]| {
            let same = same.clone();
            move |other: &lunalux_nmos::Sender| {
                ids.contains(&other.id.as_str()).then(|| same.clone())
            }
        };
        assert_eq!(
            in_same_session(&all, &all[0], &video, only(&["a1"])).map(|s| s.id.as_str()),
            Some("a1")
        );
        assert_eq!(
            in_same_session(&all, &all[0], &video, only(&["a1", "a2"])),
            None,
            "two in the session: ambiguous"
        );
        assert_eq!(
            in_same_session(&all, &all[0], &video, only(&["far"])),
            None,
            "another device's file is not asked"
        );
        // The version is not the session: a description that changed
        // since is still the same session.
        let newer = same.replace("o=- 7 1 ", "o=- 7 2 ");
        assert_eq!(
            in_same_session(&all, &all[0], &video, |other: &lunalux_nmos::Sender| {
                (other.id == "a1").then(|| newer.clone())
            })
            .map(|s| s.id.as_str()),
            Some("a1")
        );
    }

    /// N-16, the bench-day finding end to end: the OBS output's picture
    /// patched to a converter brings its sound to the converter's audio
    /// input, from the OBS output's own audio sender — not a pattern's, and
    /// not another audio sender on the same machine.
    #[test]
    fn the_obs_outputs_sound_follows_its_picture_to_a_converter() {
        let a = FakeNode::start(
            "prawnstar",
            FakeState {
                senders: vec![
                    (
                        "p1".into(),
                        "Pattern 1".into(),
                        true,
                        "239.20.20.1".into(),
                        5004,
                    ),
                    (
                        "obs-v".into(),
                        "Prawnstar OBS — video".into(),
                        true,
                        "239.20.20.5".into(),
                        5004,
                    ),
                    (
                        "obs-a".into(),
                        "Prawnstar OBS — audio".into(),
                        true,
                        "239.20.20.5".into(),
                        5006,
                    ),
                    (
                        "wall-a".into(),
                        "Wall — audio".into(),
                        true,
                        "239.20.20.9".into(),
                        5006,
                    ),
                ],
                paired_audio: vec![("p1".into(), 5006)],
                sessions: vec![
                    ("obs-v".into(), "524605692".into()),
                    ("obs-a".into(), "524605692".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "BMD_Unit_A",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("prawnstar", &a.client("prawnstar")),
            "obs-v",
            ("BMD_Unit_A", &b.client("BMD_Unit_A")),
            "r1",
            None,
        )
        .expect("the patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.5:5004".into())));
        assert_eq!(
            b.routed("r1a"),
            (true, Some("239.20.20.5:5006".into())),
            "{}",
            patched.message
        );
        let audio = patched.audio.expect("the sound followed");
        assert_eq!(audio.sender_id, "obs-a");
        assert!(
            patched
                .message
                .contains("Its audio followed to BMD_Unit_A · SDI 1/Audio"),
            "{}",
            patched.message
        );
    }

    /// N-16 (UI-07's Apply): a route whose sound followed its picture, re-made
    /// with a description that has no sound any more — tone switched off —
    /// unpatches the audio input rather than leaving it listening to a
    /// silent group, says so in the sentence Apply writes to the row's log,
    /// and leaves the sender alone, since it still feeds the picture. The
    /// audio leg is forgotten, so a later unpatch has nothing more to undo.
    #[test]
    fn a_source_that_stops_carrying_sound_unpatches_the_audio_that_followed_it() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Pattern 1".into(),
                    true,
                    "239.20.20.1".into(),
                    5004,
                )],
                paired_audio: vec![("s1".into(), 5006)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };

        connections
            .patch("a", "s1", "b", "r1", &media, true)
            .expect("the patch must go through");
        assert_eq!(b.routed("r1a"), (true, Some("239.20.20.1:5006".into())));

        // Tone off: Apply re-patches with the picture alone.
        let said = connections
            .repatch("a", "s1", "b", "r1", &sdp_for("239.20.20.1", 5004), &media)
            .expect("the re-patch must go through");

        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:5004".into())));
        assert!(!b.routed("r1a").0, "the audio input is unpatched: {said}");
        assert!(
            said.contains(
                "no longer sends sound on that output, so Converter · SDI 1/Audio was unpatched"
            ),
            "{said}"
        );
        assert!(a.sending("s1"), "the sender still feeds the picture");

        let undone = connections.unpatch("b", "r1").expect("the unpatch works");
        assert!(
            !undone.contains("SDI 1/Audio"),
            "nothing more to undo: {undone}"
        );
    }

    /// N-31: a sender on this machine whose description changes has every
    /// receiver listening to it handed the new file, once — a receiver
    /// already holding a file for the same stream is left alone, since a
    /// re-patch is a re-join. A receiver the view no longer credits to it
    /// is still found by the group it was listening to.
    #[test]
    fn a_route_follows_its_senders_new_description_once() {
        let a = FakeNode::start(
            "Wall Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Program".into(),
                    true,
                    "239.20.20.1".into(),
                    5004,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Viewer Mac",
            FakeState {
                receivers: vec![("r1".into(), "Window 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), true),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "s1", "b", "r1", &media, false)
            .expect("the patch must go through");
        wait_until(
            || {
                connections
                    .routing()
                    .nodes
                    .iter()
                    .flat_map(|n| n.devices.iter().flat_map(|d| &d.destinations))
                    .any(|d| d.id == "r1" && d.source_id.as_deref() == Some("s1"))
            },
            Duration::from_secs(5),
        );
        assert_eq!(b.activations("r1").len(), 1);

        let smaller = session_sdp_for("2", "239.20.20.1", 5004)
            .replace("width=1920; height=1080", "width=1280; height=720");
        let change = crate::follow::Changed {
            sender_id: "s1".into(),
            was_sending_to: Some("239.20.20.1:5004".into()),
            sdp: smaller.clone(),
        };
        let said = crate::follow::follow(&connections, &connections.routing(), &change, &media);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("Window 1 on Viewer Mac was handed the new one"),
            "{said:?}"
        );
        assert_eq!(b.activations("r1").len(), 2, "handed the new file");
        assert!(connections.holds("b", "r1", &smaller));

        // The same stream again, in a new session: nothing to do.
        let again = crate::follow::Changed {
            sdp: smaller.replace("o=- 2 ", "o=- 3 "),
            ..change.clone()
        };
        crate::follow::follow(&connections, &connections.routing(), &again, &media);
        assert_eq!(
            b.activations("r1").len(),
            2,
            "never handed the same stream twice"
        );

        // Credited to nobody now, but listening where the sender was.
        let mut routing = connections.routing();
        for destination in routing
            .nodes
            .iter_mut()
            .flat_map(|n| n.devices.iter_mut().flat_map(|d| d.destinations.iter_mut()))
        {
            destination.source_node = None;
            destination.source_id = None;
        }
        let found = listeners_of(&routing, "s1", Some("239.20.20.1:5004"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].receiver_id, "r1");
        assert!(listeners_of(&routing, "s1", Some("239.20.99.1:5004")).is_empty());
    }

    /// N-31: a wall tile and a Viewer window routed from one sender follow
    /// it through each of the bench day's three changes — large packets,
    /// a codec, a raster — each handed every new description once. A
    /// converter on the same route is never handed large packets: it is
    /// refused with the reason, and keeps what it had.
    #[test]
    fn a_tile_and_a_window_follow_large_packets_a_codec_and_a_raster() {
        let a = FakeNode::start(
            "the-brain",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Program".into(),
                    true,
                    "239.20.31.20".into(),
                    20002,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "prawnstar",
            FakeState {
                receivers: vec![
                    ("tile".into(), "Tile 1".into()),
                    ("window".into(), "Window 1".into()),
                    ("sdi".into(), "SDI 1".into()),
                ],
                caps: vec![("tile".into(), 8960), ("window".into(), 8960)],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), true),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        for receiver in ["tile", "window", "sdi"] {
            connections
                .patch("a", "s1", "b", receiver, &media, false)
                .expect("the patch must go through");
        }
        wait_until(
            || {
                connections
                    .routing()
                    .nodes
                    .iter()
                    .flat_map(|n| n.devices.iter().flat_map(|d| &d.destinations))
                    .filter(|d| d.source_id.as_deref() == Some("s1"))
                    .count()
                    == 3
            },
            Duration::from_secs(5),
        );
        let first = session_sdp_for("1", "239.20.31.20", 20002);
        let large = first.replace("TP=2110TPN;", "TP=2110TPN; MAXUDP=8020;");
        let coded = large.replace("raw/90000", "pyrowave/90000");
        let smaller = coded.replace("width=1920; height=1080", "width=1280; height=720");
        let mut was = first;
        for (n, now) in [large, coded, smaller].into_iter().enumerate() {
            let change = crate::follow::Changed {
                sender_id: "s1".into(),
                was_sending_to: sends_to(&was),
                sdp: now.clone(),
            };
            let said = crate::follow::follow(&connections, &connections.routing(), &change, &media);
            assert_eq!(b.activations("tile").len(), n + 2, "{said:?}");
            assert_eq!(b.activations("window").len(), n + 2, "{said:?}");
            assert_eq!(
                b.activations("sdi").len(),
                1,
                "the converter keeps its route"
            );
            assert!(
                said.iter().any(
                    |line| line.contains("SDI 1 on prawnstar could not be handed")
                        && line.contains("standard-size packets only")
                ),
                "{said:?}"
            );
            was = now;
        }
    }

    /// N-31, the patch path: a sender this controller switched on to make
    /// a route, which then describes its stream differently (a converter
    /// whose file was the one it kept while off), has the receiver handed
    /// the new description a second later — with nobody touching anything.
    #[test]
    fn a_sender_switched_on_by_a_patch_that_then_changes_is_followed() {
        let a = FakeNode::start(
            "Converter",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "SDI 1".into(),
                    false,
                    "239.20.20.1".into(),
                    5004,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Wall Mac",
            FakeState {
                receivers: vec![("r1".into(), "Tile 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "s1", "b", "r1", &media, false)
            .expect("the patch must go through");
        assert!(a.sending("s1"), "the patch switched it on");
        assert_eq!(b.routed("r1").1.as_deref(), Some("239.20.20.1:5004"));
        for sender in &mut a.state.lock().unwrap().senders {
            sender.3 = "239.20.20.9".into();
        }
        wait_until(
            || b.routed("r1").1.as_deref() == Some("239.20.20.9:5004"),
            Duration::from_secs(5),
        );
        assert_eq!(b.activations("r1").len(), 2, "handed once more, no more");
        std::thread::sleep(RECHECK_AFTER + Duration::from_millis(300));
        assert_eq!(b.activations("r1").len(), 2);
    }

    /// N-31: a sender on another LunaLux engine is that engine's to follow;
    /// the patch path's recheck leaves it alone, so the receiver is never
    /// handed the same new file twice.
    #[test]
    fn an_engines_sender_switched_on_by_a_patch_is_left_to_its_engine() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "Pattern 1".into(),
                    false,
                    "239.20.20.1".into(),
                    5004,
                )],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Wall Mac",
            FakeState {
                receivers: vec![("r1".into(), "Tile 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        connections.engines_are(|key| key == "a");
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "s1", "b", "r1", &media, false)
            .expect("the patch must go through");
        for sender in &mut a.state.lock().unwrap().senders {
            sender.3 = "239.20.20.9".into();
        }
        std::thread::sleep(RECHECK_AFTER + Duration::from_millis(500));
        assert_eq!(
            b.activations("r1").len(),
            1,
            "its engine's follower is the one"
        );
    }

    /// P-10: a pattern row's sound is a sender of its own, in its
    /// picture's session. Tone off unpatches the converter's audio input
    /// and leaves the picture routed; Tone on carries the sound back to
    /// that input without patching the picture again — and a later unpatch
    /// of the picture still takes its sound down with it.
    #[test]
    fn a_rows_sound_leaves_and_follows_again_without_touching_its_picture() {
        let sound = || {
            (
                "p1a".to_string(),
                "Pattern 1/Audio".to_string(),
                true,
                "239.20.20.1".to_string(),
                5006,
            )
        };
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![
                    (
                        "p1".into(),
                        "Pattern 1".into(),
                        true,
                        "239.20.20.1".into(),
                        5004,
                    ),
                    sound(),
                ],
                sessions: vec![("p1".into(), "777".into()), ("p1a".into(), "777".into())],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "p1", "b", "r1", &media, true)
            .expect("the patch must go through");
        assert_eq!(b.routed("r1a"), (true, Some("239.20.20.1:5006".into())));
        let pictures_patched = b.activations("r1").len();

        // Tone off: whatever listens to the sound is unpatched, and the
        // sound leaves the node.
        let listening = connections.listening_to("a", "p1a");
        assert_eq!(listening, vec![("b".to_string(), "r1a".to_string())]);
        let said = connections
            .drop_sound("b", "r1a", "Pattern 1 sends no sound now.")
            .expect("the audio input unpatches");
        assert!(said.contains("SDI 1/Audio"), "{said}");
        a.state.lock().unwrap().senders.retain(|s| s.0 != "p1a");
        assert!(!b.routed("r1a").0, "{said}");
        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:5004".into())));

        // Tone on: the sound is back on the node and follows its picture.
        a.state.lock().unwrap().senders.push(sound());
        let (fed, said) = connections
            .follow_sound("a", "p1", "b", "r1")
            .expect("the sound follows");
        assert_eq!(fed.as_deref(), Some("r1a"), "{said}");
        assert_eq!(b.routed("r1a"), (true, Some("239.20.20.1:5006".into())));
        assert!(
            said.contains("Its audio followed to Converter · SDI 1/Audio"),
            "{said}"
        );
        assert_eq!(
            b.activations("r1").len(),
            pictures_patched,
            "the picture was not patched again"
        );

        // One gesture made both; one gesture undoes both.
        let undone = connections.unpatch("b", "r1").expect("the unpatch works");
        assert!(!b.routed("r1").0 && !b.routed("r1a").0, "{undone}");
    }

    /// P-10: Apply's re-patch of a row's picture leaves its sound where it
    /// is — the sound is off the node during the restart, and following it
    /// then would unpatch the converter's audio (N-16). The route keeps its
    /// audio leg, so the sound follows again once it is back.
    #[test]
    fn a_picture_only_repatch_keeps_the_sound_and_its_leg() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                senders: vec![
                    (
                        "p1".into(),
                        "Pattern 1".into(),
                        true,
                        "239.20.20.1".into(),
                        5004,
                    ),
                    (
                        "p1a".into(),
                        "Pattern 1/Audio".into(),
                        true,
                        "239.20.20.1".into(),
                        5006,
                    ),
                ],
                sessions: vec![("p1".into(), "777".into()), ("p1a".into(), "777".into())],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![
                    ("r1".into(), "SDI 1".into()),
                    ("r1a".into(), "SDI 1/Audio".into()),
                ],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let media = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "p1", "b", "r1", &media, true)
            .expect("the patch must go through");
        // The restart: the sound is off the node.
        a.state.lock().unwrap().senders.retain(|s| s.0 != "p1a");
        connections
            .repatch_picture("a", "p1", "b", "r1", &sdp_for("239.20.20.1", 5004), &media)
            .expect("the re-patch must go through");
        assert_eq!(
            b.routed("r1a"),
            (true, Some("239.20.20.1:5006".into())),
            "the audio input was left where it was"
        );
        assert!(
            connections.route_carried_audio("b", "r1"),
            "the leg is kept"
        );
    }

    /// R-26, ADR 0020 §5: the question that decides whether a patch can
    /// work is whether this machine's media interface can receive the
    /// multicast group the sender's transport file names — checked and
    /// said *before* the PATCH goes out, rather than sent and left to
    /// silently fail. Only consulted when the receiver being patched is
    /// this machine's own, which is what `Some(&media)` stands in for
    /// here.
    #[test]
    fn a_multicast_route_this_machines_media_cannot_receive_is_refused_before_it_is_sent() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let media = LocalMedia {
            usable: false,
            reason: Some("en5 has no IPv4 address".to_string()),
        };

        let error = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            Some(&media),
        )
        .unwrap_err();

        assert!(
            error.contains("cannot receive: en5 has no IPv4 address"),
            "{error}"
        );
        assert!(
            error.contains("Settings"),
            "an operator needs somewhere to go: {error}"
        );
        assert_eq!(
            b.routed("r1"),
            (false, None),
            "the PATCH must never have been sent"
        );
    }

    /// The same broken media interface is not this controller's business
    /// when the receiver being patched belongs to somebody else's node —
    /// `None` is what a remote target passes, and nothing here should
    /// second-guess a box this machine cannot see the interfaces of.
    #[test]
    fn a_remote_receiver_is_never_second_guessed_about_media_it_cannot_be_known() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
            None,
        )
        .expect("a remote node's patch is not gated on this machine's own media interface");
        assert!(
            patched.message.starts_with("Patched"),
            "{}",
            patched.message
        );
    }

    /// M6-07's headline, in the owner's words: *"shouldnt a patch event
    /// start a source sending as soon as its needed?"* A sender that is
    /// switched off used to be refused here — "start it, then patch it",
    /// the second click they asked about. It is switched on instead.
    #[test]
    fn patching_a_sender_that_is_switched_off_starts_it() {
        let a = FakeNode::start(
            "Converter",
            a_sender("s1", "SDI 1", false, "239.10.10.1", 5004),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let patched = patch_between(
            ("Converter", &a.client("Converter")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            None,
        )
        .expect("the sender is started rather than the patch refused");

        assert!(
            patched.started_sender,
            "this controller is the reason that sender is on"
        );
        assert!(
            patched.message.starts_with("Started Converter · SDI 1."),
            "the sentence says so: {}",
            patched.message
        );
        assert!(a.sending("s1"), "and the box really is sending");
        assert_eq!(b.routed("r1"), (true, Some("239.10.10.1:5004".into())));
        assert_eq!(patched.destination.as_deref(), Some("239.10.10.1:5004"));
    }

    /// A started sender that then publishes no transport file is an input
    /// with nothing plugged into it. The sentence says *that*, and the
    /// sender goes back to being switched off — a route that never happened
    /// must not leave the box changed.
    #[test]
    fn a_sender_with_nothing_plugged_in_names_the_input_and_is_left_as_found() {
        let a = FakeNode::start(
            "Converter",
            FakeState {
                // No manifest is served for a sender that is not sending,
                // and this one never starts: the fake's `sending` flag is
                // flipped by the PATCH, but its stream stays unusable
                // because its group is empty.
                senders: vec![("s1".into(), "SDI 1".into(), false, String::new(), 0)],
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let error = patch_between(
            ("Converter", &a.client("Converter")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            None,
        )
        .unwrap_err();

        assert!(
            error.starts_with("Converter · SDI 1 has no video on its input"),
            "an operator can act on a cable, not on \"is not describing a video stream\": {error}"
        );
        assert!(error.contains("left as it was found"), "{error}");
        assert!(
            !a.sending("s1"),
            "the sender this controller started is switched off again"
        );
        assert_eq!(b.routed("r1"), (false, None));
    }

    /// Leave as found, the other way round: a sender this controller
    /// started, with nothing else listening, is switched off when its one
    /// route is unpatched.
    #[test]
    fn unpatching_switches_off_a_sender_this_controller_started() {
        let a = FakeNode::start(
            "Converter",
            a_sender("s1", "SDI 1", false, "239.10.10.1", 5004),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let patched = patch_between(
            ("Converter", &a.client("Converter")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            None,
        )
        .unwrap();
        assert!(a.sending("s1"));

        let route = Route {
            to_node: "bench".into(),
            receiver_id: "r1".into(),
            from_node: "converter".into(),
            sender_id: "s1".into(),
            sender_name: patched.sender_name,
            started_sender: patched.started_sender,
            destination: patched.destination,
            audio_receiver: None,
        };
        unpatch_on(("Converter", &b.client("Bench Mac")), "r1").ok();
        let said = settle_sender_with(("Converter", &a.client("Converter")), &route, &[]);

        assert!(said.contains("was switched off again"), "{said}");
        assert!(said.contains("nothing else is routed from it"), "{said}");
        assert!(!a.sending("s1"));
    }

    /// …and never when somebody else is watching it. Switching off a
    /// sender to tidy up after one route, while another is live, is a
    /// controller doing harm while being helpful.
    #[test]
    fn unpatching_leaves_a_sender_alone_when_something_else_is_routed_from_it() {
        let a = FakeNode::start(
            "Converter",
            a_sender("s1", "SDI 1", true, "239.10.10.1", 5004),
        );
        let route = Route {
            to_node: "bench".into(),
            receiver_id: "r1".into(),
            from_node: "converter".into(),
            sender_id: "s1".into(),
            sender_name: "SDI 1".into(),
            started_sender: true,
            destination: Some("239.10.10.1:5004".into()),
            audio_receiver: None,
        };
        let said = settle_sender_with(
            ("Converter", &a.client("Converter")),
            &route,
            &["Studio Mac · Viewer 2".to_string()],
        );
        assert_eq!(
            said,
            "Converter · SDI 1 is left sending: Studio Mac · Viewer 2 is still routed from it."
        );
        assert!(a.sending("s1"), "and it really was left alone");
    }

    /// The other half of leave-as-found: a sender that was already sending
    /// before this controller ever touched it is never switched off, and
    /// the sentence says why it is still on.
    #[test]
    fn a_sender_this_controller_did_not_start_is_never_switched_off() {
        let said = left_as_found(
            &Route {
                to_node: "bench".into(),
                receiver_id: "r1".into(),
                from_node: "converter".into(),
                sender_id: "s1".into(),
                sender_name: "SDI 1".into(),
                started_sender: false,
                destination: Some("239.10.10.1:5004".into()),
                audio_receiver: None,
            },
            "Converter",
        );
        assert_eq!(
            said,
            "Converter · SDI 1 is left sending — it was already sending before this route was \
             made."
        );
    }

    /// The routing view's own reading of "is anything else listening to
    /// this", which is what stands between an unpatch and somebody else's
    /// stream.
    #[test]
    fn other_routes_are_counted_across_every_node_but_the_one_being_unpatched() {
        let listener = |id: &str, name: &str, receiving: bool, to: &str| DestinationView {
            id: id.into(),
            name: name.into(),
            also_called: None,
            essence: "video".into(),
            receiving,
            listening_to: Some(to.into()),
            source: None,
            source_node: None,
            source_id: None,
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: None,
        };
        let node = |key: &str, label: &str, destinations: Vec<DestinationView>| NodeView {
            key: key.into(),
            label: label.into(),
            endpoint: format!("{key}:7811"),
            is_self: false,
            reachable: true,
            can_be_routed: true,
            note: None,
            detail: None,
            devices: vec![DeviceView {
                id: "d".into(),
                name: "Device".into(),
                sources: Vec::new(),
                destinations,
            }],
        };
        let routing = Routing {
            supported: true,
            running: true,
            message: None,
            self_note: None,
            network_note: None,
            nodes: vec![
                node(
                    "bench",
                    "Bench Mac",
                    vec![listener("r1", "Viewer 1", true, "239.10.10.1:5004")],
                ),
                node(
                    "studio",
                    "Studio Mac",
                    vec![
                        listener("r9", "Viewer 2", true, "239.10.10.1:5004"),
                        // Pointed there but switched off, and one pointed
                        // somewhere else entirely. Neither is a reason to
                        // leave a sender running.
                        listener("r8", "Viewer 3", false, "239.10.10.1:5004"),
                        listener("r7", "Viewer 4", true, "239.20.20.2:6000"),
                    ],
                ),
            ],
        };

        assert_eq!(
            other_routes_to(&routing, "239.10.10.1:5004", ("bench", "r1")),
            ["Studio Mac · Viewer 2"]
        );
        assert_eq!(
            name_of_receiver(&routing, "r7").as_deref(),
            Some("Studio Mac · Viewer 4")
        );
        assert_eq!(and_list(&["one".into()]), "one is");
        assert_eq!(
            and_list(&["one".into(), "two".into(), "three".into()]),
            "one, two and three are"
        );
    }

    /// A node that publishes no connection API — LunaLux's own, until
    /// M6-04 — is refused by name rather than PATCHed at a guessed URL.
    #[test]
    fn a_node_that_cannot_be_routed_to_says_so_naming_itself() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer".into())],
                routable: false,
                ..Default::default()
            },
        );
        let error = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
            None,
        )
        .unwrap_err();
        assert!(error.starts_with("Bench Mac: "), "{error}");
        assert!(error.contains("cannot be patched from here"), "{error}");
        assert_eq!(b.routed("r1"), (false, None));
    }

    /// The panel's own view of a node, read the way the page renders it.
    #[test]
    fn a_node_reads_as_its_own_label_with_its_resources_under_it() {
        let node = FakeNode::start(
            "2110 IP Video Converter",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "SDI 1".into(),
                    true,
                    "239.10.10.1".into(),
                    5004,
                )],
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let view = read_node_fresh(&node.discovered("bmd_nmos_10-0-0-2"), false);

        // The name in the list is the node's own, not the one mDNS spells
        // it with — one of those is a name, the other is an address.
        assert_eq!(view.key, "bmd_nmos_10-0-0-2");
        assert_eq!(view.label, "2110 IP Video Converter");
        assert!(view.reachable && view.can_be_routed);
        assert_eq!(view.devices.len(), 1);
        assert_eq!(view.devices[0].sources[0].name, "SDI 1");
        assert_eq!(
            view.devices[0].sources[0].format.as_deref(),
            Some("1920x1080p60"),
            "the format comes from the sender's own transport file"
        );
        assert_eq!(
            view.devices[0].sources[0].destination.as_deref(),
            Some("239.10.10.1:5004")
        );
        assert!(!view.devices[0].destinations[0].receiving);
    }

    /// The bench converter answers its devices in the order SDI 3, SDI 1,
    /// SDI 2, and its senders in no order at all. An operator scanning a
    /// column for "SDI 2" should not have to hunt for it.
    #[test]
    fn a_nodes_resources_are_listed_in_the_order_a_person_reads_them() {
        let node = FakeNode::start(
            "Converter",
            FakeState {
                senders: vec![
                    (
                        "s3".into(),
                        "SDI 3".into(),
                        true,
                        "239.10.10.3".into(),
                        5006,
                    ),
                    (
                        "s1".into(),
                        "SDI 1".into(),
                        true,
                        "239.10.10.1".into(),
                        5004,
                    ),
                    (
                        "s2".into(),
                        "SDI 2".into(),
                        true,
                        "239.10.10.2".into(),
                        5005,
                    ),
                ],
                receivers: vec![("r2".into(), "SDI 2".into()), ("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let view = read_node_fresh(&node.discovered("box"), false);
        let names: Vec<&str> = view.devices[0]
            .sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        assert_eq!(names, ["SDI 1", "SDI 2", "SDI 3"]);
        let names: Vec<&str> = view.devices[0]
            .destinations
            .iter()
            .map(|destination| destination.name.as_str())
            .collect();
        assert_eq!(names, ["SDI 1", "SDI 2"]);
    }

    /// Every naming split the two devices on this bench actually use.
    #[test]
    fn a_resource_is_listed_by_whichever_name_says_more() {
        // The converter's senders: the description is the label plus the
        // essence, so it is the whole name and there is no second line.
        assert_eq!(
            listing_name("SDI 1", "SDI 1/Audio"),
            ("SDI 1/Audio".to_string(), None)
        );
        assert_eq!(listing_name("SDI 1", "SDI 1"), ("SDI 1".to_string(), None));
        // Our own node: two different facts, neither inside the other.
        assert_eq!(
            listing_name(
                "LunaLux Demo — colour bars",
                "LunaLux pattern sender on 239.21.10.1"
            ),
            (
                "LunaLux Demo — colour bars".to_string(),
                Some("LunaLux pattern sender on 239.21.10.1".to_string())
            )
        );
        // A device that gives only one name is listed by the one it gave.
        assert_eq!(
            listing_name("", "SDI 1/Audio"),
            ("SDI 1/Audio".to_string(), None)
        );
        assert_eq!(listing_name("SDI 1", ""), ("SDI 1".to_string(), None));
        assert_eq!(listing_name("  ", ""), ("unnamed".to_string(), None));
    }

    /// A node with an empty list is shown, not hidden. Ours has no
    /// receivers until M6-04 and an operator who cannot see their own
    /// machine in a controller has no way to tell that from a fault.
    #[test]
    fn a_node_with_nothing_on_it_is_still_listed_honestly() {
        let node = FakeNode::start(
            "LunaLux (10.0.0.100)",
            FakeState {
                routable: false,
                ..Default::default()
            },
        );
        let view = read_node_fresh(&node.discovered("LunaLux"), true);
        assert!(view.is_self);
        assert!(view.reachable);
        assert!(!view.can_be_routed);
        assert_eq!(view.devices.len(), 1);
        assert!(view.devices[0].sources.is_empty());
        assert!(view.devices[0].destinations.is_empty());
    }

    /// A node that has gone off the network is listed with a sentence
    /// about it, never dropped and never a bare address.
    #[test]
    fn an_unreachable_node_keeps_its_place_in_the_list_with_a_reason() {
        let unreachable = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let node = DiscoveredNode {
            name: "gone".into(),
            fullname: "gone._nmos-node._tcp.local.".into(),
            host: "127.0.0.1".into(),
            port: unreachable,
            address: None,
            api_versions: vec![ApiVersion::new(1, 3)],
            api_proto: "http".into(),
            api_auth: false,
            counters: None,
            priority: None,
            interface_indices: vec![1],
            changes: 0,
        };
        let view = read_node_fresh(&node, false);
        assert!(!view.reachable);
        let note = view.note.expect("an unreachable node says why");
        assert!(note.contains("powered on"), "{note}");
    }

    /// Cross-node attribution: a receiver on B showing the sender on A that
    /// is feeding it. Matching only within a node would show the route the
    /// sprint exists for as coming from nowhere.
    #[test]
    fn a_route_across_two_nodes_is_named_by_the_sender_feeding_it() {
        let mut routing = Routing {
            supported: true,
            running: true,
            message: None,
            self_note: None,
            network_note: None,
            nodes: vec![
                NodeView {
                    key: "a".into(),
                    label: "Pattern Mac".into(),
                    endpoint: "a:7811".into(),
                    is_self: true,
                    reachable: true,
                    can_be_routed: false,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "LunaLux".into(),
                        sources: vec![SourceView {
                            id: "s1".into(),
                            name: "Demo".into(),
                            also_called: None,
                            essence: "video".into(),
                            format: Some("1920x1080p60".into()),
                            destination: Some("239.20.20.1:6000".into()),
                            note: None,
                            media_type: Some("video/raw".into()),
                            sending: Some(true),
                            signal_in: Some(true),
                            received_by: Vec::new(),
                            kind: SourceKind::ThirdParty,
                            max_udp: None,
                        }],
                        destinations: Vec::new(),
                    }],
                },
                NodeView {
                    key: "b".into(),
                    label: "Converter".into(),
                    endpoint: "b:8090".into(),
                    is_self: false,
                    reachable: true,
                    can_be_routed: true,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "SDI 1".into(),
                        sources: Vec::new(),
                        destinations: vec![DestinationView {
                            id: "r1".into(),
                            name: "SDI 1".into(),
                            also_called: None,
                            essence: "video".into(),
                            receiving: true,
                            listening_to: Some("239.20.20.1:6000".into()),
                            source: None,
                            source_node: None,
                            source_id: None,
                            note: None,
                            media_types: Vec::new(),
                            signal: None,
                            signal_by: None,
                            signal_reason: None,
                            two_senders: false,
                            broken: None,
                            max_udp: None,
                        }],
                    }],
                },
            ],
        };
        attribute_sources(&mut routing);
        let destination = &routing.nodes[1].devices[0].destinations[0];
        assert_eq!(destination.source.as_deref(), Some("Pattern Mac · Demo"));
        // UI-03: and *who* that is, so the page can compare identities
        // rather than rebuilding the sentence above and comparing strings.
        assert_eq!(destination.source_node.as_deref(), Some("a"));
        assert_eq!(destination.source_id.as_deref(), Some("s1"));
    }

    /// UI-03: a receiver the wire cannot account for is credited to the
    /// route this controller remembers making to it.
    ///
    /// [`attribute_sources`] can only match a receiver to a sender that
    /// publishes where it is sending. A sender whose transport file could
    /// not be read leaves a row that is plainly receiving something and
    /// attributed to nobody — and that row is a receiver the operator very
    /// possibly just patched from this page. Its own record is the answer.
    #[test]
    fn a_route_the_wire_cannot_explain_is_credited_to_the_one_we_made() {
        let mut routing = routing_with_an_unattributed_receiver();
        attribute_sources(&mut routing);
        assert_eq!(
            routing.nodes[1].devices[0].destinations[0].source_node, None,
            "the fixture is meant to be one the wire cannot attribute"
        );

        attribute_remembered(
            &mut routing,
            &[Route {
                to_node: "b".into(),
                receiver_id: "r1".into(),
                from_node: "a".into(),
                sender_id: "s1".into(),
                sender_name: "Demo".into(),
                started_sender: true,
                destination: Some("239.20.20.1:6000".into()),
                audio_receiver: None,
            }],
        );
        let destination = &routing.nodes[1].devices[0].destinations[0];
        assert_eq!(destination.source_node.as_deref(), Some("a"));
        assert_eq!(destination.source_id.as_deref(), Some("s1"));
        // Written the way a person reads it, with the node's *label* —
        // a `Route` holds the key, which is not what the panel shows.
        assert_eq!(destination.source.as_deref(), Some("Pattern Mac · Demo"));
    }

    /// The other half of the same rule: the record is this controller's
    /// intent at the time, and the network is the truth now. Somebody may
    /// have re-patched that receiver from a panel we never hear from, so a
    /// destination the wire *did* account for is left exactly as the wire
    /// left it.
    #[test]
    fn what_the_wire_says_outranks_what_this_controller_remembers() {
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[0].devices[0].sources[0].destination = Some("239.20.20.1:6000".into());
        attribute_sources(&mut routing);
        attribute_remembered(
            &mut routing,
            &[Route {
                to_node: "b".into(),
                receiver_id: "r1".into(),
                from_node: "a".into(),
                sender_id: "somebody-elses-idea".into(),
                sender_name: "Stale".into(),
                started_sender: true,
                destination: Some("239.20.20.1:6000".into()),
                audio_receiver: None,
            }],
        );
        let destination = &routing.nodes[1].devices[0].destinations[0];
        assert_eq!(destination.source_id.as_deref(), Some("s1"));
        assert_eq!(destination.source.as_deref(), Some("Pattern Mac · Demo"));
    }

    /// A receiver that is switched off is nobody's route, however recently
    /// this controller filled it — the record is only taken out by an
    /// unpatch that succeeded, and a box switched off at its front panel
    /// never told us.
    #[test]
    fn a_receiver_that_is_not_receiving_is_credited_to_nobody() {
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[1].devices[0].destinations[0].receiving = false;
        attribute_sources(&mut routing);
        attribute_remembered(
            &mut routing,
            &[Route {
                to_node: "b".into(),
                receiver_id: "r1".into(),
                from_node: "a".into(),
                sender_id: "s1".into(),
                sender_name: "Demo".into(),
                started_sender: true,
                destination: Some("239.20.20.1:6000".into()),
                audio_receiver: None,
            }],
        );
        assert_eq!(
            routing.nodes[1].devices[0].destinations[0].source_node,
            None
        );
    }

    /// MV-18: a sender is named the way this list shows it — its node,
    /// then itself — for the tile it is patched into to say.
    #[test]
    fn a_sender_is_named_by_its_node_and_itself() {
        let routing = routing_with_an_unattributed_receiver();
        assert_eq!(
            sender_name(&routing, "s1").as_deref(),
            Some("Pattern Mac · Demo")
        );
        assert_eq!(sender_name(&routing, "nobody"), None);
    }

    /// A Mac sending, a converter receiving it, and a sender that does not
    /// say where it is sending — so nothing on the wire ties the two
    /// together. The shape of the bench bug UI-03 came from.
    /// ADR 0035 decision 7: a receiver reporting nothing arriving from a
    /// large-packet sender says to check the switch; from a standard one
    /// it says nothing more, and a reason the receiver gave comes first.
    #[test]
    fn nothing_arriving_from_a_large_packet_sender_says_check_the_switch() {
        use lunalux_node_service::ReceiverReport;
        let mut routing = routing_with_an_unattributed_receiver();
        let tile = |id: &str| DestinationView {
            id: id.into(),
            name: id.into(),
            also_called: None,
            essence: "video".into(),
            receiving: true,
            listening_to: None,
            source: Some("Pattern Mac · Demo".into()),
            source_node: Some("a".into()),
            source_id: Some("s1".into()),
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: Some(8960),
        };
        routing.nodes[0].devices[0].destinations = vec![tile("t1")];
        let nothing = ReceiverReport {
            listening: Some(Duration::from_secs(20)),
            last_frame_age: Some(Duration::from_millis(2_500)),
            ..ReceiverReport::NOT_LISTENING
        };
        let reports = HashMap::from([("t1".to_string(), nothing)]);

        let mut standard = routing.clone();
        judge_from_receivers(&mut standard, &reports);
        judge_signal(&mut standard);
        let t1 = &standard.nodes[0].devices[0].destinations[0];
        assert_eq!(t1.signal, Some(false));
        assert_eq!(
            t1.signal_reason, None,
            "a standard sender: no switch to blame"
        );

        routing.nodes[0].devices[0].sources[0].max_udp = Some(8020);
        judge_from_receivers(&mut routing, &reports);
        judge_signal(&mut routing);
        let t1 = &routing.nodes[0].devices[0].destinations[0];
        assert_eq!(t1.signal, Some(false));
        assert_eq!(t1.signal_reason.as_deref(), Some(NOTHING_ARRIVING_JUMBO));
        assert_eq!(
            NOTHING_ARRIVING_JUMBO,
            "Nothing is arriving. Check that the switch passes jumbo frames."
        );
        // Judged again, as the App does after the controller: still one
        // sentence, not two.
        judge_signal(&mut routing);
        assert_eq!(
            routing.nodes[0].devices[0].destinations[0]
                .signal_reason
                .as_deref(),
            Some(NOTHING_ARRIVING_JUMBO)
        );
    }

    /// N-31: a receiver hearing two senders on its group says so on its
    /// row, naming the group and both, while its frames still arrive.
    #[test]
    fn two_senders_on_a_group_is_said_on_the_row_while_frames_arrive() {
        use lunalux_node_service::ReceiverReport;
        let mut routing = routing_with_an_unattributed_receiver();
        let tile = DestinationView {
            id: "t1".into(),
            name: "Tile 1".into(),
            also_called: None,
            essence: "video".into(),
            receiving: true,
            listening_to: Some("239.20.31.1:5004".into()),
            source: None,
            source_node: None,
            source_id: None,
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: None,
        };
        routing.nodes[0].devices[0].destinations = vec![tile];
        let glitching = ReceiverReport {
            listening: Some(Duration::from_secs(20)),
            last_frame_age: Some(Duration::from_millis(10)),
            two_senders: Some((
                std::net::Ipv4Addr::new(10, 0, 0, 100),
                std::net::Ipv4Addr::new(10, 0, 0, 99),
            )),
            ..ReceiverReport::NOT_LISTENING
        };
        let reports = HashMap::from([("t1".to_string(), glitching)]);
        judge_from_receivers(&mut routing, &reports);
        judge_signal(&mut routing);
        let t1 = &routing.nodes[0].devices[0].destinations[0];
        assert_eq!(t1.signal, Some(true), "frames arrive");
        assert!(t1.two_senders);
        assert_eq!(
            t1.signal_reason.as_deref(),
            Some("Two senders on 239.20.31.1:5004: 10.0.0.100 and 10.0.0.99.")
        );
    }

    /// N-20: a sender that turned large packets on while a converter was
    /// patched to it — a wall's output, whose page cannot see its routes —
    /// leaves that route broken, and saying why; a tile that takes them is
    /// not.
    #[test]
    fn a_route_whose_sender_went_large_under_a_standard_receiver_reads_broken() {
        let mut routing = routing_with_an_unattributed_receiver();
        routing.nodes[0].devices[0].sources[0].max_udp = Some(8020);
        let converter = &mut routing.nodes[1].devices[0].destinations[0];
        converter.source_node = Some("a".into());
        converter.source_id = Some("s1".into());
        let mut tile = converter.clone();
        tile.id = "t1".into();
        tile.name = "Tile 1".into();
        tile.max_udp = Some(8960);
        routing.nodes[1].devices[0].destinations.push(tile);
        judge_broken(&mut routing);
        let rows = &routing.nodes[1].devices[0].destinations;
        let why = rows[0]
            .broken
            .as_deref()
            .expect("the converter's route is broken");
        assert!(
            why.starts_with("Pattern Mac · Demo sends large packets."),
            "{why}"
        );
        assert!(why.contains("takes standard-size packets only"), "{why}");
        assert_eq!(rows[1].broken, None, "a tile that takes 8960 is fine");
    }

    /// N-20: every source says what it is. This machine's by the keys its
    /// node registered them under, another engine's by its own word, an
    /// older engine's as a pattern row, anything else third-party.
    #[test]
    fn every_source_says_what_kind_of_sender_it_is() {
        assert_eq!(
            SourceKind::of_key("pattern:Bars"),
            Some(SourceKind::Pattern)
        );
        assert_eq!(
            SourceKind::of_key("lunalux-multiview:wall2/wall20"),
            Some(SourceKind::Wall)
        );
        assert_eq!(
            SourceKind::of_key("lunalux-obs:3f2a"),
            Some(SourceKind::Obs)
        );
        assert_eq!(
            SourceKind::of_key("lunalux-viewer:w1"),
            Some(SourceKind::Viewer)
        );
        assert_eq!(SourceKind::of_key("demo"), None);
        for kind in [
            SourceKind::Pattern,
            SourceKind::Wall,
            SourceKind::Obs,
            SourceKind::Viewer,
            SourceKind::ThirdParty,
        ] {
            assert_eq!(SourceKind::parse(kind.as_str()), Some(kind));
        }
        assert!(!SourceKind::ThirdParty.is_lunalux());
        assert!(SourceKind::Wall.is_lunalux());

        let source = |id: &str| SourceView {
            id: id.into(),
            name: id.into(),
            also_called: None,
            essence: "video".into(),
            format: None,
            destination: None,
            note: None,
            media_type: None,
            sending: Some(true),
            signal_in: Some(true),
            received_by: Vec::new(),
            kind: SourceKind::ThirdParty,
            max_udp: None,
        };
        let node = |key: &str, is_self: bool, device: &str, ids: &[&str]| NodeView {
            key: key.into(),
            label: key.into(),
            endpoint: String::new(),
            is_self,
            reachable: true,
            can_be_routed: true,
            note: None,
            detail: None,
            devices: vec![DeviceView {
                id: "d".into(),
                name: device.into(),
                sources: ids.iter().map(|id| source(id)).collect(),
                destinations: Vec::new(),
            }],
        };
        let mut routing = Routing {
            nodes: vec![
                node("me", true, "prawnstar", &["row", "wall"]),
                node("brain", false, "the-brain", &["obs", "unsaid"]),
                node("old", false, "LunaLux", &["x"]),
                node("bmd", false, "SDI 1", &["sdi"]),
            ],
            ..Routing::default()
        };
        let known = HashMap::from([
            (("me".to_string(), "row".to_string()), SourceKind::Pattern),
            (("me".to_string(), "wall".to_string()), SourceKind::Wall),
            (("brain".to_string(), "obs".to_string()), SourceKind::Obs),
        ]);
        classify(&mut routing, &known, &["brain".to_string()]);
        let kinds: Vec<(&str, &str)> = routing
            .nodes
            .iter()
            .flat_map(|n| &n.devices[0].sources)
            .map(|s| (s.id.as_str(), s.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("row", "pattern"),
                ("wall", "wall"),
                ("obs", "obs"),
                ("unsaid", "pattern"),
                ("x", "pattern"),
                ("sdi", "third-party"),
            ]
        );
    }

    fn routing_with_an_unattributed_receiver() -> Routing {
        Routing {
            supported: true,
            running: true,
            nodes: vec![
                NodeView {
                    key: "a".into(),
                    label: "Pattern Mac".into(),
                    endpoint: "a:7811".into(),
                    is_self: true,
                    reachable: true,
                    can_be_routed: false,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "LunaLux".into(),
                        sources: vec![SourceView {
                            id: "s1".into(),
                            name: "Demo".into(),
                            also_called: None,
                            essence: "video".into(),
                            format: Some("1920x1080p60".into()),
                            destination: None,
                            note: None,
                            media_type: Some("video/raw".into()),
                            sending: Some(true),
                            signal_in: Some(true),
                            received_by: Vec::new(),
                            kind: SourceKind::ThirdParty,
                            max_udp: None,
                        }],
                        destinations: Vec::new(),
                    }],
                },
                NodeView {
                    key: "b".into(),
                    label: "Converter".into(),
                    endpoint: "b:8090".into(),
                    is_self: false,
                    reachable: true,
                    can_be_routed: true,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "SDI 1".into(),
                        sources: Vec::new(),
                        destinations: vec![DestinationView {
                            id: "r1".into(),
                            name: "SDI 1".into(),
                            also_called: None,
                            essence: "video".into(),
                            receiving: true,
                            listening_to: Some("239.20.20.1:6000".into()),
                            source: None,
                            source_node: None,
                            source_id: None,
                            note: None,
                            media_types: Vec::new(),
                            signal: None,
                            signal_by: None,
                            signal_reason: None,
                            two_senders: false,
                            broken: None,
                            max_udp: None,
                        }],
                    }],
                },
            ],
            ..Routing::default()
        }
    }

    /// Blocks until `condition` is true, or panics — never spins forever
    /// on a worker thread that has hung.
    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// R-29's headline regression: a node slow to read must never make the
    /// published view drop below what discovery still lists. Before the
    /// fix, the worker rebuilt into an empty `Vec` and pushed as each node
    /// was read, so the slow node's entry — and only its entry — was
    /// missing from every publish made while its read was in flight. This
    /// samples hard through that exact window and must find both nodes in
    /// every single sample.
    #[test]
    fn a_slow_node_never_makes_the_published_list_shrink() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));

        // The very first pass legitimately climbs from nothing — wait it
        // out before the part of the test that must not see a dip.
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );

        // Now make the second node slow, and force a fresh pass to read it
        // that way.
        b.set_delay(Duration::from_millis(150));
        connections.refresh_now();

        let deadline = Instant::now() + Duration::from_millis(900);
        let mut samples = 0;
        while Instant::now() < deadline {
            let routing = connections.routing();
            let keys: Vec<&str> = routing.nodes.iter().map(|n| n.key.as_str()).collect();
            assert!(
                keys.contains(&"a") && keys.contains(&"b"),
                "a node discovery still lists must never be missing from a published view, but \
                 got {keys:?}"
            );
            samples += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            samples > 10,
            "the sampling window must run long enough to actually catch the old bug"
        );
    }

    /// The other half: a node discovery has genuinely stopped listing
    /// *does* leave the published view — the one way R-29 says a node may
    /// go, as opposed to a read that is merely slow or that failed once.
    #[test]
    fn a_node_discovery_drops_leaves_the_published_view() {
        let a = FakeNode::start(
            "Pattern Mac",
            FakeState {
                routable: true,
                ..Default::default()
            },
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );

        directory.set_nodes_for_test(vec![(a.discovered("a"), false)]);
        connections.refresh_now();

        wait_until(
            || connections.routing().nodes.len() == 1,
            Duration::from_secs(5),
        );
        let routing = connections.routing();
        assert_eq!(routing.nodes.len(), 1);
        assert_eq!(routing.nodes[0].key, "a");
    }

    /// A node whose read fails outright — as opposed to one merely slow —
    /// is shown with what it last reported and a note saying the read
    /// failed, rather than either dropped or silently left looking
    /// healthy on stale data.
    #[test]
    fn a_failed_read_keeps_the_stale_view_with_a_note() {
        let stale = NodeView {
            key: "b".into(),
            label: "Converter".into(),
            endpoint: "b:8090".into(),
            is_self: false,
            reachable: true,
            can_be_routed: true,
            note: None,
            detail: None,
            devices: vec![DeviceView {
                id: "d".into(),
                name: "Device".into(),
                sources: Vec::new(),
                destinations: Vec::new(),
            }],
        };
        let fresh = NodeView {
            key: "b".into(),
            label: "b".into(),
            endpoint: "b:8090".into(),
            is_self: false,
            reachable: false,
            can_be_routed: false,
            note: Some("Converter is not answering.".into()),
            detail: Some("connection refused".into()),
            devices: Vec::new(),
        };

        let merged = stale_with_note(stale.clone(), fresh);

        assert_eq!(
            merged.devices, stale.devices,
            "what it last reported is kept, not wiped to empty"
        );
        assert!(!merged.reachable);
        assert!(
            !merged.can_be_routed,
            "a node that just failed to answer must not still offer Patch"
        );
        let note = merged.note.expect("a failed read says so");
        assert!(note.contains("not answering"), "{note}");
        assert!(note.contains("last reported"), "{note}");
    }

    /// [`Connections::patch`]'s own half of R-26: it has to work out
    /// *whether* the target is this machine's own node before deciding
    /// whether a broken `LocalMedia` applies at all — [`patch_between`]'s
    /// tests above cover the gating logic itself once that decision is
    /// made.
    #[test]
    fn patch_only_gates_on_local_media_when_the_target_is_this_machines_own_node() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), true),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );

        let broken = LocalMedia {
            usable: false,
            reason: Some("en5 has no IPv4 address".to_string()),
        };
        let error = connections
            .patch("a", "s1", "b", "r1", &broken, true)
            .unwrap_err();
        assert!(
            error.contains("cannot receive: en5 has no IPv4 address"),
            "{error}"
        );
        assert_eq!(b.routed("r1"), (false, None), "the PATCH was never sent");
    }

    /// The same broken `LocalMedia`, but the target is a stranger's node —
    /// this controller has no view of that box's media interface, so the
    /// patch must go through exactly as it would with nothing to check.
    #[test]
    fn patch_never_gates_a_remote_nodes_route_on_this_machines_own_media() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );

        let broken = LocalMedia {
            usable: false,
            reason: Some("en5 has no IPv4 address".to_string()),
        };
        let message = connections
            .patch("a", "s1", "b", "r1", &broken, true)
            .expect("a remote node's own media is not this controller's to second-guess");
        assert!(message.starts_with("Patched"), "{message}");
    }

    /// A converter as a power cycle leaves it (N-21): every sender off,
    /// its addresses kept.
    fn power_cycled() -> FakeState {
        FakeState {
            senders: vec![
                (
                    "s1".into(),
                    "SDI 1".into(),
                    false,
                    "239.10.10.1".into(),
                    5004,
                ),
                (
                    "s1a".into(),
                    "SDI 1/Audio".into(),
                    false,
                    "239.10.10.2".into(),
                    5006,
                ),
                (
                    "s2".into(),
                    "SDI 2".into(),
                    false,
                    "239.10.10.3".into(),
                    5004,
                ),
            ],
            routable: true,
            ..Default::default()
        }
    }

    fn sources_on(connections: &Connections, key: &str) -> Vec<Option<bool>> {
        connections
            .routing()
            .nodes
            .iter()
            .filter(|node| node.key == key)
            .flat_map(|node| node.devices.iter().flat_map(|d| &d.sources))
            .map(|source| source.sending)
            .collect()
    }

    /// N-21's acceptance against a fake node: a device with every sender
    /// off, Turn all on, one request per sender, and the rows read sending
    /// on the next poll. A second press finds nothing to do and asks
    /// nothing of the box.
    #[test]
    fn turn_all_on_sends_one_request_per_sender_and_the_rows_read_sending() {
        let a = FakeNode::start("BMD Unit A", power_cycled());
        let directory = Arc::new(NodeDirectory::for_test(vec![(a.discovered("a"), false)]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || sources_on(&connections, "a") == vec![Some(false); 3],
            Duration::from_secs(5),
        );

        let said = connections
            .switch_all_on("a", DEVICE)
            .expect("every sender turns on");
        assert_eq!(said, "Turned on 3 senders on Box.");
        let mut asked = a.sender_patches();
        asked.sort();
        assert_eq!(asked, ["s1", "s1a", "s2"], "one request per sender");
        wait_until(
            || sources_on(&connections, "a") == vec![Some(true); 3],
            Duration::from_secs(5),
        );

        let again = connections.switch_all_on("a", DEVICE).unwrap();
        assert_eq!(again, "Every sender on Box is already on.");
        assert_eq!(a.sender_patches().len(), 3, "nothing is asked twice");
    }

    /// A device that refuses one sender says why, in the device's own
    /// words, names what did turn on, and is not asked again.
    #[test]
    fn a_refusal_says_why_and_is_never_repeated() {
        let a = FakeNode::start(
            "BMD Unit A",
            FakeState {
                refusing: vec![(
                    "s2".into(),
                    r#"{"code":400,"error":"Sender is locked","debug":null}"#.into(),
                )],
                senders: vec![(
                    "s0".into(),
                    "SDI 0".into(),
                    true,
                    "239.10.10.9".into(),
                    5004,
                )]
                .into_iter()
                .chain(power_cycled().senders)
                .collect(),
                ..power_cycled()
            },
        );

        let error = switch_device_on(
            ("BMD Unit A", &a.client("BMD Unit A")),
            DEVICE,
            "BMD Unit A",
        )
        .unwrap_err();

        assert_eq!(
            error,
            "Turned on 2 of 4 senders on BMD Unit A.\n1 was already on.\nSDI 2 would not turn \
             on. The device said: \"Sender is locked\""
        );
        let mut asked = a.sender_patches();
        asked.sort();
        assert_eq!(
            asked,
            ["s1", "s1a", "s2"],
            "one request to each sender that was off, the refused one included, and none to \
             the one already on"
        );
        assert!(a.sending("s1") && a.sending("s1a") && !a.sending("s2"));
    }

    /// Turn on moves the switch and nothing else, and a sender already on
    /// is not asked at all.
    #[test]
    fn turning_one_sender_on_moves_only_its_switch() {
        let a = FakeNode::start("BMD Unit A", power_cycled());
        let client = a.client("BMD Unit A");

        let said = switch_sender(("BMD Unit A", &client), "s2", true, &[]).unwrap();
        assert_eq!(said, "BMD Unit A · SDI 2 is on.");
        assert!(a.sending("s2") && !a.sending("s1"));
        // The fake asserts the PATCH carried only `master_enable` and its
        // activation; the address it kept is what it now describes.
        let format = client
            .stream_format(&client.senders().unwrap()[2])
            .expect("it describes its stream once on");
        assert_eq!(
            format.destination.map(|d| d.to_string()).as_deref(),
            Some("239.10.10.3:5004")
        );

        let again = switch_sender(("BMD Unit A", &client), "s2", true, &[]).unwrap();
        assert_eq!(again, "BMD Unit A · SDI 2 is on.");
        assert_eq!(a.sender_patches(), ["s2"]);
    }

    /// Off is refused while something is receiving the sender, and the
    /// sentence names it. With nothing receiving, off is off.
    #[test]
    fn a_sender_something_is_receiving_is_not_turned_off() {
        let a = FakeNode::start(
            "BMD Unit A",
            a_sender("s1", "SDI 1", true, "239.10.10.1", 5004),
        );
        let client = a.client("BMD Unit A");

        let error = switch_sender(
            ("BMD Unit A", &client),
            "s1",
            false,
            &["BMD Unit B · SDI 1".to_string()],
        )
        .unwrap_err();
        assert_eq!(
            error,
            "BMD Unit A · SDI 1 is left on: BMD Unit B · SDI 1 is receiving it."
        );
        assert!(a.sending("s1") && a.sender_patches().is_empty());

        let said = switch_sender(("BMD Unit A", &client), "s1", false, &[]).unwrap();
        assert_eq!(said, "BMD Unit A · SDI 1 is off.");
        assert!(!a.sending("s1"));
    }

    /// The controller's own Off reads who is receiving from the view: a
    /// sender patched to a receiver on another node says so on its row,
    /// and Off through the controller (the page's and the API's path) is
    /// refused.
    #[test]
    fn a_patched_source_says_who_receives_it_and_is_not_turned_off() {
        let a = FakeNode::start(
            "Converter",
            a_sender("s1", "SDI 1", true, "239.10.10.1", 5004),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let directory = Arc::new(NodeDirectory::for_test(vec![
            (a.discovered("a"), false),
            (b.discovered("b"), false),
        ]));
        let connections = Connections::start(Arc::clone(&directory));
        wait_until(
            || connections.routing().nodes.len() == 2,
            Duration::from_secs(5),
        );
        let local = LocalMedia {
            usable: true,
            reason: None,
        };
        connections
            .patch("a", "s1", "b", "r1", &local, true)
            .unwrap();
        let received_by = || {
            connections
                .routing()
                .nodes
                .iter()
                .find(|node| node.key == "a")
                .and_then(|node| node.devices.first())
                .and_then(|device| device.sources.first())
                .map(|source| source.received_by.clone())
                .unwrap_or_default()
        };
        wait_until(|| !received_by().is_empty(), Duration::from_secs(5));
        assert_eq!(received_by(), ["Bench Mac · Viewer 1"]);

        let error = connections.switch("a", "s1", false).unwrap_err();
        assert!(
            error.contains("Bench Mac · Viewer 1 is receiving it"),
            "{error}"
        );
        assert!(a.sending("s1"));
    }

    #[test]
    fn a_devices_refusal_is_read_as_words_only_when_it_has_some() {
        assert_eq!(
            device_words(r#"{"code":400,"error":"Sender is locked","debug":null}"#).as_deref(),
            Some("Sender is locked")
        );
        assert_eq!(device_words("Bad Request").as_deref(), Some("Bad Request"));
        assert_eq!(device_words("{"), None, "a document cut at its first line");
        assert_eq!(device_words(r#"{"code":400}"#), None);
        assert_eq!(device_words("  "), None);
    }

    /// One HTTP request to the engine's own server, as a page or a script
    /// sends it: `(status, body)`.
    fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, serde_json::Value) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the engine listens");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (
            status,
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }

    /// N-21 end to end, through the engine's own HTTP server — the route
    /// the page and an automation system both call — to a fake converter
    /// that has just been power-cycled. Everything but DNS-SD is real:
    /// the server, the App, the controller's worker and its polls.
    #[test]
    fn the_api_turns_a_power_cycled_device_on_and_the_view_says_sending() {
        let a = FakeNode::start("BMD Unit A", power_cycled());
        let dir = std::env::temp_dir().join(format!("lunalux-n21-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = lunalux_config::Config::default();
        config.bench.results = dir.join("results");
        let app = crate::app::App::new(config, dir.join("config.toml"));
        app.spawn_discovery(NodeDirectory::for_test(vec![(a.discovered("a"), false)]));
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let served = Arc::clone(&app);
        std::thread::spawn(move || {
            let _ = crate::server::serve(served, ([127, 0, 0, 1], port).into());
        });
        // The server binds on its own thread: ask only once it listens.
        wait_until(
            || TcpStream::connect(("127.0.0.1", port)).is_ok(),
            Duration::from_secs(5),
        );

        let sending = || -> Vec<serde_json::Value> {
            let (_, view) = http(port, "GET", "/api/connections", "");
            view["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|node| node["key"] == "a")
                .flat_map(|node| node["devices"].as_array().cloned().unwrap_or_default())
                .flat_map(|device| device["sources"].as_array().cloned().unwrap_or_default())
                .map(|source| source["sending"].clone())
                .collect()
        };
        wait_until(
            || sending() == vec![serde_json::Value::Bool(false); 3],
            Duration::from_secs(10),
        );

        let (status, answer) = http(
            port,
            "POST",
            "/api/v1/connections/switch-all",
            &format!(r#"{{"node":"a","device":"{DEVICE}"}}"#),
        );
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["message"], "Turned on 3 senders on Box.");
        assert_eq!(a.sender_patches().len(), 3, "one request per sender");
        wait_until(
            || sending() == vec![serde_json::Value::Bool(true); 3],
            Duration::from_secs(10),
        );

        // And one sender off again, by the same API, nothing receiving it.
        let (status, answer) = http(
            port,
            "POST",
            "/api/v1/connections/switch",
            r#"{"node":"a","sender":"s2","on":false}"#,
        );
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["message"], "BMD Unit A · SDI 2 is off.");
        assert!(!a.sending("s2") && a.sending("s1"));
    }

    // -----------------------------------------------------------------
    // N-26: what the poll costs a converter
    // -----------------------------------------------------------------

    /// A converter's shape: three SDI channels, each a video, an audio and
    /// an ancillary sender and receiver — nine of each, as the bench units
    /// list them. SDI 1 transmitting, the rest off.
    fn converter() -> FakeNode {
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for channel in 1..=3u16 {
            for (suffix, offset) in [("", 0u16), ("/Audio", 2), ("/Ancillary", 4)] {
                let name = format!("SDI {channel}{suffix}");
                let id = format!("s{channel}{offset}");
                senders.push((
                    id,
                    name.clone(),
                    channel == 1,
                    format!("239.10.10.{channel}"),
                    5004 + offset,
                ));
                receivers.push((format!("r{channel}{offset}"), name));
            }
        }
        FakeNode::start(
            "2110 IP Video Converter 3x3G",
            FakeState {
                senders,
                receivers,
                routable: true,
                ..Default::default()
            },
        )
    }

    fn requests(node: &FakeNode) -> Vec<String> {
        std::mem::take(&mut node.state.lock().unwrap().requests)
    }

    /// The senders a run of requests asked IS-05 `active` of, by id, sorted.
    fn senders_asked(asked: &[String]) -> Vec<String> {
        let mut ids: Vec<String> = asked
            .iter()
            .filter_map(|r| {
                r.strip_prefix("GET /x-nmos/connection/v1.1/single/senders/")?
                    .strip_suffix("/active")
            })
            .map(str::to_string)
            .collect();
        ids.sort();
        ids
    }

    /// The acceptance's first count: a steady pass asks a converter for
    /// its lists and one round-robin refresh — six requests, where every
    /// pass used to cost 32 — plus, since N-27, one IS-05 read for each
    /// sender IS-04 says is not active, and shows exactly what a first pass
    /// shows.
    #[test]
    fn a_steady_pass_costs_six_requests_and_one_per_inactive_sender() {
        let node = converter();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        let first = read_node(&discovered, false, &mut memory, false);
        let first_cost = requests(&node).len();
        let steady = read_node(&discovered, false, &mut memory, false);
        let asked = requests(&node);
        let inactive = ["s20", "s22", "s24", "s30", "s32", "s34"];
        assert!(
            asked.len() <= 6 + inactive.len(),
            "a steady pass asked {} things: {asked:#?}",
            asked.len()
        );
        assert_eq!(senders_asked(&asked), inactive, "{asked:#?}");
        assert!(
            asked.iter().all(|request| request.starts_with("GET ")),
            "the poll only reads: {asked:?}"
        );
        assert!(
            first_cost > asked.len(),
            "a first pass reads everything once"
        );
        assert_eq!(
            format!("{:?}", steady.devices),
            format!("{:?}", first.devices),
            "what the page shows does not change"
        );
        // And what it shows is still right: SDI 1 on, SDI 2 off.
        let sources: Vec<_> = steady.devices.iter().flat_map(|d| &d.sources).collect();
        let named = |name: &str| sources.iter().find(|s| s.name == name).unwrap();
        assert_eq!(named("SDI 1").sending, Some(true));
        assert_eq!(named("SDI 2").sending, Some(false));
        assert_eq!(named("SDI 1").format.as_deref(), Some("1920x1080p60"));
    }

    /// A sender switched on another way — at the box, or by another
    /// controller — reads on in the next pass, from IS-04 alone: a sender
    /// IS-04 says is active is not asked IS-05.
    #[test]
    fn a_sender_switched_on_another_way_shows_on_in_the_next_pass() {
        let node = converter();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        read_node(&discovered, false, &mut memory, false);
        requests(&node);
        node.set_sending("s20", true);
        let view = read_node(&discovered, false, &mut memory, false);
        let sdi2 = view
            .devices
            .iter()
            .flat_map(|d| &d.sources)
            .find(|s| s.name == "SDI 2")
            .unwrap();
        assert_eq!(sdi2.sending, Some(true));
        let asked = requests(&node);
        assert_eq!(
            senders_asked(&asked),
            ["s22", "s24", "s30", "s32", "s34"],
            "on came from IS-04; only the senders it says are not active were asked"
        );
        // Its transport file was read again, because its version moved.
        assert!(
            asked.iter().any(|r| r.contains("/x-manifest/s20.sdp")),
            "{asked:?}"
        );
    }

    /// Right after an action, a sender whose IS-04 moved is read back from
    /// IS-05 once — in case a device's IS-04 lags its own switch — and every
    /// receiver's state is read again.
    #[test]
    fn after_an_action_what_moved_is_read_back_from_is_05() {
        let node = converter();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        read_node(&discovered, false, &mut memory, false);
        requests(&node);
        node.set_sending("s30", true);
        read_node(&discovered, false, &mut memory, true);
        let asked = requests(&node);
        assert_eq!(
            senders_asked(&asked),
            ["s20", "s22", "s24", "s30", "s32", "s34"],
            "the sender that moved, once, and those IS-04 says are not active: {asked:?}"
        );
        let receiver_reads = asked
            .iter()
            .filter(|r| r.contains("/single/receivers/") && r.ends_with("/active"))
            .count();
        assert_eq!(receiver_reads, 9, "{asked:?}");
    }

    /// The first pass after a page arrives counts as one after an action;
    /// a sender the poll has never seen has not moved, so a fresh engine
    /// asks IS-05 only of the senders IS-04 says are not active.
    #[test]
    fn a_sender_seen_for_the_first_time_has_not_moved() {
        let node = converter();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        read_node(&discovered, false, &mut memory, true);
        let asked = requests(&node);
        assert_eq!(
            senders_asked(&asked),
            ["s20", "s22", "s24", "s30", "s32", "s34"],
            "{asked:?}"
        );
    }

    /// Unit A at the bench, 2026-10-10 (N-27): every sender switched on, and
    /// nothing on its three audio inputs — IS-04 `subscription.active` false
    /// beside IS-05 `master_enable` true, and no transport file. Its nine
    /// receivers idle, as they were.
    fn unit_a() -> FakeNode {
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for channel in 1..=3u16 {
            for (suffix, offset) in [("", 0u16), ("/Audio", 2), ("/Ancillary", 4)] {
                receivers.push((
                    format!("r{channel}{offset}"),
                    format!("SDI {channel}{suffix}"),
                ));
                // An empty group is this fake's "nothing on its input".
                let group = if suffix == "/Audio" {
                    String::new()
                } else {
                    format!("239.10.10.{channel}")
                };
                senders.push((
                    format!("s{channel}{offset}"),
                    format!("SDI {channel}{suffix}"),
                    true,
                    group,
                    5004 + offset,
                ));
            }
        }
        FakeNode::start(
            "BMD Unit A",
            FakeState {
                senders,
                receivers,
                routable: true,
                ..Default::default()
            },
        )
    }

    /// N-27: a sender switched on with no signal reads **on, no signal in**,
    /// not off, and costs one IS-05 read a pass — three on Unit A, not nine.
    #[test]
    fn a_sender_on_with_no_signal_in_reads_on_no_signal_in() {
        let node = unit_a();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        read_node(&discovered, false, &mut memory, false);
        requests(&node);
        let view = read_node(&discovered, false, &mut memory, false);
        let asked = requests(&node);
        // This pass's round-robin refresh is a receiver. A pass whose turn
        // falls on an audio sender's missing transport file costs one more:
        // the client lists the senders again to word the 404 (N-27's notes).
        assert!(asked.len() <= 6 + 3, "{asked:#?}");
        assert_eq!(senders_asked(&asked), ["s12", "s22", "s32"], "{asked:#?}");

        let sources: Vec<_> = view.devices.iter().flat_map(|d| &d.sources).collect();
        let named = |name: &str| sources.iter().find(|s| s.name == name).unwrap();
        for channel in 1..=3 {
            let audio = named(&format!("SDI {channel}/Audio"));
            assert_eq!(
                (audio.sending, audio.signal_in),
                (Some(true), Some(false)),
                "on, no signal in"
            );
            let video = named(&format!("SDI {channel}"));
            assert_eq!((video.sending, video.signal_in), (Some(true), Some(true)));
        }
    }

    /// N-27: switching on a sender that is already on, with nothing on its
    /// input, is not an error and asks the box nothing; the sentence says
    /// what is true.
    #[test]
    fn switching_on_a_sender_on_with_no_signal_in_says_so() {
        let node = unit_a();
        let client = node.client("BMD Unit A");
        let said = switch_sender(("BMD Unit A", &client), "s12", true, &[]).unwrap();
        assert_eq!(
            said,
            "BMD Unit A · SDI 1/Audio is on. Nothing is coming in on its input."
        );
        assert!(node.sender_patches().is_empty());
    }

    /// N-27: the heading's switch acts only on senders IS-05 says are off,
    /// so on Unit A it leaves the three with no signal in alone.
    #[test]
    fn the_heading_switch_leaves_a_sender_on_with_no_signal_in_alone() {
        let node = unit_a();
        let client = node.client("BMD Unit A");
        let said = switch_device_on(("BMD Unit A", &client), DEVICE, "BMD Unit A").unwrap();
        assert_eq!(said, "Every sender on BMD Unit A is already on.");
        assert!(node.sender_patches().is_empty());
    }

    /// A node that stops answering is asked once — no retries — then left
    /// alone for a doubling pause, and comes back on its first good answer.
    #[test]
    fn a_node_that_stalls_is_left_alone_and_comes_back_on_its_first_good_answer() {
        let node = converter();
        let discovered = node.discovered("bmd_nmos_10-0-0-2");
        let mut memory = NodeMemory::default();
        node.state.lock().unwrap().silent = true;

        let view = read_node(&discovered, false, &mut memory, false);
        assert!(!view.reachable);
        assert_eq!(
            requests(&node).len(),
            1,
            "one request, no retry, and a failure ends the pass"
        );
        memory
            .backoff
            .judge(&view.label, view.reachable, Duration::ZERO);
        assert!(memory.backoff.resting());
        assert_eq!(memory.backoff.pause, BACKOFF_FIRST);
        // Each failure doubles the pause, to the cap.
        for _ in 0..6 {
            memory.backoff.judge(&view.label, false, Duration::ZERO);
        }
        assert_eq!(memory.backoff.pause, BACKOFF_CAP);
        // A slow answer counts as a failure too.
        let mut slow = Backoff::default();
        slow.judge("box", true, NODE_TIMEOUT);
        assert!(slow.resting());

        // Its pause over, it answers: the first good read resets it.
        node.state.lock().unwrap().silent = false;
        memory.backoff.until = Some(std::time::Instant::now());
        assert!(!memory.backoff.resting());
        let view = read_node(&discovered, false, &mut memory, false);
        assert!(view.reachable);
        memory
            .backoff
            .judge(&view.label, view.reachable, Duration::from_millis(5));
        assert!(!memory.backoff.resting());
        assert!(memory.backoff.pause.is_zero());
    }

    /// The poll keeps its 5 s pace only while a page reads the view; a page
    /// arriving after a quiet spell asks for a pass at once.
    #[test]
    fn the_poll_slows_when_nobody_watches_and_a_page_brings_it_back() {
        let shared = Arc::new(Shared::default());
        assert!(!shared.watched(), "nobody has looked yet");
        let connections = Connections {
            shared: Arc::clone(&shared),
            directory: Arc::new(NodeDirectory::for_test(Vec::new())),
            thread: None,
        };
        connections.watched();
        assert!(shared.watched());
        assert!(
            shared.wanted.load(Ordering::Acquire),
            "a page after a quiet spell gets a pass at once"
        );
        shared.wanted.store(false, Ordering::Release);
        connections.watched();
        assert!(
            !shared.wanted.load(Ordering::Acquire),
            "a page that keeps reading just keeps the pace"
        );
        *shared.page_read.lock().unwrap() =
            Some(std::time::Instant::now() - WATCHED_FOR - Duration::from_secs(1));
        assert!(!shared.watched(), "30 s without a read is nobody looking");
    }
}
