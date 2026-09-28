//! The tool's shared state: one device, one bench interface, one results
//! directory, one run at a time.
//!
//! Locks are fine here and everywhere else in this tool — it is control
//! plane, not the hot path (conventions.md). What matters is that no lock
//! is ever held while something slow happens: the status poller does its
//! device and network work first and only then swaps the result in, so a
//! browser polling the page never waits on a device that has been
//! unplugged.
//!
//! # The settings can change while the tool runs
//!
//! Which device, which interface and which results directory used to be
//! command-line arguments fixed for the life of the process. R-01 makes
//! them a saved configuration an operator edits from the Settings panel,
//! so they live behind one lock together ([`Settings`]) rather than as
//! three separate fields: a save that changed the device without changing
//! its client, or the interface without the status poll that reads it,
//! would be a bench measuring one machine and reporting another.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunalux_config::{Config, SavedStream, StreamLibrary};
use lunalux_net::find_interface;
use lunalux_nmos::registration::{Registrar, RegistrationState, RegistrationStatus};
use lunalux_nmos::{Destination, NmosClient, Receiver, StreamSource, TcpTransport};
use lunalux_nmos_node::{Node, ReceiverChange, SenderChange};
use lunalux_node_service::Service;

use crate::arrival;
use crate::catalog;
use crate::connections::{Connections, LocalMedia, Routing};
use crate::demo::{self, DemoHandle, DemoRequest, DemoState};
use crate::discovery::{Directory, NodeDirectory};
use crate::launcher::{ProcessLauncher, SystemProcessLauncher};
use crate::receiving::Receiving;
use crate::results::ResultsStore;
use crate::run::{self, RunContext, RunHandle, RunRequest, RunState};
use crate::sdp_paste::{self, Understood};
use crate::settings;
use crate::started::StartedRows;
use crate::status::{self, BenchStatus};
use crate::viewers::{self, Answer, Claimed, Feed, Happened, Via, Viewers};
use crate::watch::{self, WatchHandle, WatchState};

/// How often the bench status refreshes when nobody is running a test.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// How long to listen before patching a receiver, to check the stream it
/// would be pointed at is actually on the wire. This is a single,
/// deliberate check before an operator's own action — unlike
/// `status::ARRIVAL_SAMPLE`'s recurring background cost, it happens once
/// per Patch press, so it can afford to be sure rather than brief.
const PRE_PATCH_ARRIVAL_CHECK: Duration = Duration::from_millis(600);

/// This machine's configuration and the two things built from it.
///
/// Kept together so [`App::save_settings`] swaps all three at once: the
/// client points at the configured device, the store writes to the
/// configured directory, and nothing can be half-changed.
struct Settings {
    config: Config,
    device: NmosClient<TcpTransport>,
    results: ResultsStore,
    streams: StreamLibrary,
}

impl Settings {
    fn from_config(config: Config) -> Self {
        let (address, port) = config.device_endpoint(None, None);
        Self {
            device: NmosClient::connect(&address, port),
            results: ResultsStore::new(config.results_dir(None)),
            streams: config.stream_library(None),
            config,
        }
    }
}

/// One row's generator, or the absence of one: the lock a Start, a Stop
/// and a poll of that row all queue on.
///
/// Shared rather than owned by the map, so the outer lock is held only
/// long enough to clone this out — a row taking its three seconds to die
/// must not hold up the page asking another row how it is doing.
type DemoRow = Arc<Mutex<Option<Arc<DemoHandle>>>>;

pub struct App {
    settings: Mutex<Settings>,
    /// The file the Settings panel writes to. Fixed for the life of the
    /// process: it is where this configuration came from.
    config_path: PathBuf,
    status: Mutex<BenchStatus>,
    /// The current run, or the last one that finished — the UI keeps
    /// showing a finished run's verdict until another is started.
    run: Mutex<Option<Arc<RunHandle>>>,
    /// Whether *anything* — a Run's measurement, a Watch's viewer, whatever
    /// a later feature adds — is currently pulling packets off the wire.
    /// The status poller's arrival sample stands down while this is true
    /// (`refresh_status`); see `crate::receiving` for why this is a count
    /// with a guard rather than a bool a caller has to remember to clear.
    receiving: Receiving,
    /// The one standalone Watch session, showing however many channels
    /// have been asked for in a single viewer process (M4-14). Pressing
    /// Watch on another channel restarts it with the larger set rather
    /// than starting a second process, because on Darwin a second process
    /// means a second capture tap and taps are charged per interface, not
    /// per stream.
    ///
    /// `None` only before the first Watch of the session; a finished
    /// session stays here so the UI keeps showing what happened, the same
    /// way a finished test run stays visible.
    watch: Mutex<Option<Arc<WatchHandle>>>,
    /// The final state of channels that have left the live session — a
    /// channel stopped out of a set of three, or every channel of a
    /// session replaced by a later one. Keyed by channel, and kept for
    /// exactly the reason above: a row that vanishes when the window
    /// closes takes its snapshot link with it.
    finished_watches: Mutex<HashMap<String, WatchState>>,
    /// Every viewer slot's window and what it is showing (V-05). Not the
    /// Watch session above: a slot's window is its own process, opened by
    /// the operator or by a route, and closed only by the operator.
    viewers: Mutex<Viewers>,
    /// What each slot's window says it is receiving, by slot key (N-13):
    /// a window sends its stream's running totals every time it asks, and
    /// these turn them into the report the node service files for that
    /// slot's receiver.
    viewer_meters: Mutex<HashMap<String, lunalux_node_service::Meter>>,
    /// What a standalone Watch window says it is receiving, by channel
    /// label (N-14): the same idea as `viewer_meters`, for `viewer-dev
    /// --sdp`, which is not a viewer slot and asks nothing of `self.viewers`
    /// — it already knows what to show, and only reports what arrived.
    watch_meters: Mutex<HashMap<String, lunalux_node_service::Meter>>,
    /// The port this page is served on, fixed at startup — what a window
    /// this machine starts is told to ask for its feed on. The settings'
    /// own port can be changed by a Save and only takes effect on the next
    /// start, so it is not the same thing.
    page_port: u16,
    /// This machine's Test Pattern Sender rows — one continuous
    /// `lunalux-pattern` session each, optionally patched onto a box's
    /// receiver (M4-11, N of them at G-02, named at ADR 0024).
    ///
    /// **Keyed by row name, not by position.** A row *is* its name now:
    /// the name is what its NMOS identity hangs off, so it is also what a
    /// running generator has to be filed under. Keyed by position, an
    /// operator who reordered the list in Settings would find a running
    /// stream answering to a different row's Stop button.
    ///
    /// Rows arrive lazily — an entry appears the first time something asks
    /// about that row — because the list is an operator setting that can
    /// change under a running Bench, and a fixed-size vector built at
    /// startup could not follow it. An absent entry and a `None` entry
    /// mean the same thing: that row has never been started. A finished
    /// session stays for the same "keep showing what happened" reason
    /// `watch` does, including for a row that has since been renamed away
    /// — it is the only record of what that stream did.
    ///
    /// A lock per row rather than one over the lot: stopping one row waits
    /// for its generator to actually die, and that must not hold up the
    /// page asking another row how it is doing. The outer lock is held
    /// only long enough to clone the inner one out.
    demos: Mutex<HashMap<String, DemoRow>>,
    /// The rows that were sending, and with what, kept across a restart
    /// (N-11, [`crate::started`]).
    started: StartedRows,
    /// Whether this launch has started those rows again yet. Once per
    /// process: after that the file only follows the operator.
    resumed: AtomicBool,
    /// Spawns `viewer-dev` or `lunalux-pattern`, for a standalone Watch, a
    /// run whose test opens one, and a Demo sender. Shared so every path
    /// shares one "has the binary been built yet" check per binary.
    launcher: Arc<dyn ProcessLauncher>,
    /// How patient a Demo's wait for its sender to reach the wire is.
    /// Production's own budget unless overridden — the seam
    /// `tests/demo_smoke.rs` uses so a fake launcher's already-there
    /// traffic doesn't cost real seconds of waiting (R-09).
    demo_arrival_budget: demo::ArrivalBudget,
    /// How patient the loopback check's wait for its own sender to reach
    /// the wire is. The same seam as `demo_arrival_budget`, for the same
    /// reason (R-09), for the one catalog test that starts its own sender.
    loopback_arrival_budget: demo::ArrivalBudget,
    /// How long a PTP row waits for the clock to lock before it starts
    /// free-running (N-15): [`demo::PTP_LOCK_WAIT`] unless a test says
    /// otherwise.
    ptp_lock_wait: Mutex<Duration>,
    /// This machine's NMOS node (ADR 0018) — one per machine, hosted here.
    ///
    /// Bench *hosts* it and nothing more: the node is
    /// `lunalux-nmos-node`, which knows nothing about this tool, so the
    /// same node moves to a standalone daemon later without its resources
    /// changing identity. Built once at startup rather than rebuilt on a
    /// settings save, because a node that changed its address mid-session
    /// would be a different node to everything watching — see
    /// [`App::save_settings`], which says so to the operator instead.
    node: Arc<Node>,
    /// The machine node service (ADR 0022): how the other LunaLux
    /// applications on this machine — the OBS plugin first — put their own
    /// senders and receivers on the node above.
    ///
    /// Bench is its **host**, exactly as it is the node's, and for the same
    /// reason: the service is `lunalux-node-service`, which knows nothing
    /// about this tool, so the day a standalone daemon takes the node over
    /// it takes this with it and no client changes a line. Served on the
    /// page's own loopback port under a versioned prefix (`crate::server`),
    /// because the one thing that must never happen is this reaching a
    /// network.
    node_service: Arc<Service>,
    /// The NMOS nodes discovered on this network, once something has
    /// asked for them. `None` until [`App::spawn_discovery`] is called —
    /// which only the binary does, so a test that builds an `App` does not
    /// start browsing the developer's network (the same reason
    /// [`App::spawn_status_poller`] is separate from construction).
    discovery: Mutex<Option<Arc<NodeDirectory>>>,
    /// What keeps this machine's node registered with an NMOS registry,
    /// once there is one to keep it on (N-04, ADR 0021).
    ///
    /// `None` in two very different situations, which is why the *status*
    /// rather than this is what the page reads: a test's `App`, which
    /// never started one, and a machine with no NMOS link, which has no
    /// network to look for a registry on. Neither is a fault — a bench
    /// with no registry anywhere is the peer-to-peer path this project
    /// started from, and it is the floor rather than a degradation.
    ///
    /// Held for the life of the process: dropping it deregisters this
    /// machine and stops the heartbeat.
    registrar: Mutex<Option<Arc<Registrar>>>,
    /// The controller's view of what is routed where, and the two actions
    /// that change it (M6-05). Starts with discovery, since a controller
    /// with nothing to control is not worth a thread.
    connections: Mutex<Option<Arc<Connections>>>,
    /// What this machine's own receivers are doing, in words, for the one
    /// case NMOS cannot express: a stream was routed here that this
    /// machine could not open a window for (M6-04). Keyed by slot name.
    receiver_notes: Mutex<Vec<(String, String)>>,
    /// The name this machine goes by on the network, fixed at startup for
    /// the same reason the node's own label is (`interfaces/
    /// configuration.md`): a node that renames itself mid-session is a
    /// different node to everything watching it.
    ///
    /// Every slot's advertised label is built from this, so it is settled
    /// once here rather than recomputed per slot against settings that
    /// may have been saved since (M6-08, `crate::slots`).
    machine_label: String,
    /// The address this machine's node was built with — what a controller
    /// reads back in `href`, `manifest_href` and the generated
    /// `LunaLux (<address>)` label.
    ///
    /// Kept only so that [`App::stale_address_note`] can notice when it
    /// has stopped being true. It is deliberately *not* a thing that gets
    /// updated: `interfaces/configuration.md` ratifies that "the node
    /// binds its identity at startup and does not follow a mid-session
    /// settings change — a node that changes address mid-session is a
    /// different node to everything watching it (restart Bench to move
    /// it)". R-24 found that a media NIC returning on a different address
    /// puts the machine in exactly that state without anybody editing a
    /// setting, so what changes here is that it is *said* rather than
    /// left silent. Whether the node should follow the address instead is
    /// the architect's call, recorded in R-24's SESSION-NOTES.
    ///
    /// `crate::node::host` only ever answers its own literal fallback,
    /// `"localhost"`, when the node's NMOS link could not be resolved at
    /// all — so this string doubles as "did the node come up at startup",
    /// which is what R-33's `App::nmos_would_start_now` compares against
    /// the same settings read live.
    node_address: String,
    /// The address this machine is serving its *own* registry on, when it
    /// is (ADR 0023), so the page can say so.
    ///
    /// Set once at startup and never again: hosting is decided before
    /// anything is served and a machine that started one keeps it for the
    /// process's life, exactly as the node does. A `Mutex` rather than a
    /// constructor argument only because `bring_up_nmos` runs after the
    /// `App` exists — the node it hosts is the `App`'s own.
    hosted_registry: Mutex<Option<SocketAddr>>,
}

/// Which door filled a slot — or that nothing has.
///
/// The distinction is worth drawing because the two are undone
/// differently from the operator's side: a stream a controller routed
/// here goes when that controller unroutes it (or when this machine
/// closes the window and says so), while one pasted in here is this
/// machine's own to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotSource {
    /// Nothing is in it. Still a destination — that is the whole point of
    /// declaring slots up front (ADR 0018).
    Empty,
    /// Fed here, from a pasted or saved SDP.
    Manual,
    /// Routed here by a controller over IS-05.
    Nmos,
}

impl SlotSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            SlotSource::Empty => "empty",
            SlotSource::Manual => "manual",
            SlotSource::Nmos => "nmos",
        }
    }
}

/// One slot as the Viewer tab draws it.
#[derive(Debug, Clone)]
pub struct SlotState {
    /// What the operator called it.
    pub name: String,
    /// What a controller on another machine sees (`crate::slots`).
    pub label: String,
    pub source: SlotSource,
    /// Whether this slot's window is open (V-05) — or one is on its way.
    pub window_open: bool,
    /// What the window said it could not do with what it was given.
    pub problem: Option<String>,
    /// The one thing NMOS cannot express: a sentence about a route that
    /// arrived and could not be shown (M6-04).
    pub note: Option<String>,
}

/// What an engine has on air (R-43): see [`App::on_air`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnAir {
    /// The pattern rows sending, by name.
    pub sending: Vec<String>,
    /// The viewer slots showing something, by name.
    pub receiving: Vec<String>,
}

impl OnAir {
    /// Whether quitting would take anything off the air.
    pub fn is_empty(&self) -> bool {
        self.sending.is_empty() && self.receiving.is_empty()
    }
}

/// When a window a slot needs may open (V-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opening {
    /// At once: a controller has just routed here.
    Now,
    /// On the status tick, once Bench has been up long enough — see
    /// [`App::apply_receiver_change_then`].
    OnTick,
}

/// What a slot's window is told when it asks (V-05): which slot it is,
/// what the network calls it, and what to show.
#[derive(Debug, Clone)]
pub struct ViewerAnswer {
    pub name: String,
    pub label: String,
    pub answer: Answer,
}

/// Whether `requested` actually asks to change `setting` from what
/// `current` already has, as opposed to merely carrying forward a value the
/// browser's always-resend-the-whole-form design included untouched. Used
/// by [`App::save_settings`] so a blocking problem that was already true
/// before this save started does not also refuse whatever the operator
/// *did* change.
///
/// Every setting [`Config::problems`] can mark blocking is matched here
/// explicitly; a setting name this does not recognise is treated as
/// changed, so an unrecognised blocking problem still gets the old,
/// unconditionally-safe all-or-nothing refusal rather than silently
/// slipping through.
fn setting_changed(setting: &str, requested: &Config, current: &Config) -> bool {
    match setting {
        "network.interface" => requested.network.interface != current.network.interface,
        "node.interface" => requested.node.interface != current.node.interface,
        "send.first_group" => requested.send.groups.first_group != current.send.groups.first_group,
        "send.group_count" => requested.send.groups.group_count != current.send.groups.group_count,
        "send.port" => requested.send.groups.port != current.send.groups.port,
        "send.ttl" => requested.send.ttl != current.send.ttl,
        "receive.first_group" => {
            requested.receive.groups.first_group != current.receive.groups.first_group
        }
        "receive.group_count" => {
            requested.receive.groups.group_count != current.receive.groups.group_count
        }
        "receive.port" => requested.receive.groups.port != current.receive.groups.port,
        "bench.results" => requested.bench.results != current.bench.results,
        _ => true,
    }
}

impl App {
    /// Starts the tool with an explicit configuration.
    ///
    /// The configuration is always passed in, never fetched: `main` reads
    /// the file (and applies whatever flags it was given), and every test
    /// builds one in code. That is what keeps `cargo test` independent of
    /// whatever `~/Library/Application Support/LunaLux/config.toml` says
    /// on the machine running it.
    pub fn new(config: Config, config_path: PathBuf) -> Arc<Self> {
        Self::new_with_launcher(config, config_path, Arc::new(SystemProcessLauncher))
    }

    /// [`App::new`] with the process launcher named explicitly — the seam
    /// `tests/watch_smoke.rs` and `tests/demo_smoke.rs` use to drive a fake
    /// `viewer-dev`/`lunalux-pattern` instead of opening a real GPU window
    /// or sending real packets in CI. Demo's arrival wait keeps production's
    /// own budget; see [`App::new_with_launcher_and_demo_arrival_budget`]
    /// for the seam that overrides it too.
    pub fn new_with_launcher(
        config: Config,
        config_path: PathBuf,
        launcher: Arc<dyn ProcessLauncher>,
    ) -> Arc<Self> {
        Self::new_with_launcher_and_demo_arrival_budget(
            config,
            config_path,
            launcher,
            demo::ArrivalBudget::default(),
        )
    }

    /// [`App::new_with_launcher`] with a Demo sender's arrival wait named
    /// explicitly too — the seam `tests/demo_smoke.rs` uses so a fake
    /// launcher's simulated traffic doesn't cost the real
    /// `ArrivalBudget::production` seconds a `cargo build`'s process
    /// startup needs (R-09). The loopback check's own wait keeps
    /// production's budget; see
    /// [`App::new_with_launcher_and_arrival_budgets`] for the seam that
    /// overrides it too.
    pub fn new_with_launcher_and_demo_arrival_budget(
        config: Config,
        config_path: PathBuf,
        launcher: Arc<dyn ProcessLauncher>,
        demo_arrival_budget: demo::ArrivalBudget,
    ) -> Arc<Self> {
        Self::new_with_launcher_and_arrival_budgets(
            config,
            config_path,
            launcher,
            demo_arrival_budget,
            demo::ArrivalBudget::default(),
        )
    }

    /// [`App::new_with_launcher`] with both a Demo sender's and the
    /// loopback check's arrival waits named explicitly — the most general
    /// constructor, for a smoke test that drives the loopback check through
    /// a fake launcher and needs its sender to count as "arrived" without
    /// `ArrivalBudget::production`'s real seconds of patience (R-09, the
    /// same reason `demo_arrival_budget` exists).
    pub fn new_with_launcher_and_arrival_budgets(
        config: Config,
        config_path: PathBuf,
        launcher: Arc<dyn ProcessLauncher>,
        demo_arrival_budget: demo::ArrivalBudget,
        loopback_arrival_budget: demo::ArrivalBudget,
    ) -> Arc<Self> {
        let settings = Settings::from_config(config);
        let status = status::poll(
            &settings.device,
            &interface_of(&settings.config),
            false,
            settings.config.send_destination(None),
            settings.config.receive_destination(None, None),
        );
        let node_address = crate::node::host(&settings.config);
        let machine_label = settings.config.node_label(&node_address);
        let node = crate::node::build(
            &settings.config,
            &config_path,
            settings.config.node_port(None),
        );
        let node_service = Arc::new(Service::new(Arc::clone(&node)));
        // OBS-12: every app that attaches is told which Bench it reached,
        // the same string `/api/status` reports.
        node_service.set_host_version(crate::VERSION);
        let started = StartedRows::beside(&config_path);
        let page_port = settings.config.bench.port;
        Arc::new(Self {
            node,
            node_service,
            machine_label,
            node_address,
            hosted_registry: Mutex::new(None),
            discovery: Mutex::new(None),
            registrar: Mutex::new(None),
            connections: Mutex::new(None),
            receiver_notes: Mutex::new(Vec::new()),
            settings: Mutex::new(settings),
            config_path,
            status: Mutex::new(status),
            run: Mutex::new(None),
            receiving: Receiving::new(),
            watch: Mutex::new(None),
            finished_watches: Mutex::new(HashMap::new()),
            viewers: Mutex::new(Viewers::new(std::time::Instant::now())),
            viewer_meters: Mutex::new(HashMap::new()),
            watch_meters: Mutex::new(HashMap::new()),
            page_port,
            demos: Mutex::new(HashMap::new()),
            started,
            resumed: AtomicBool::new(false),
            launcher,
            demo_arrival_budget,
            loopback_arrival_budget,
            ptp_lock_wait: Mutex::new(demo::PTP_LOCK_WAIT),
        })
    }

    /// How long a pattern row on PTP waits for this machine's clock to lock
    /// before it starts free-running instead — for tests, which cannot
    /// spend [`demo::PTP_LOCK_WAIT`] finding out.
    pub fn set_ptp_lock_wait(&self, wait: Duration) {
        *self.ptp_lock_wait.lock().unwrap() = wait;
    }

    /// The device client, cloned out so nothing slow happens under the
    /// settings lock.
    fn device(&self) -> NmosClient<TcpTransport> {
        self.settings.lock().unwrap().device.clone()
    }

    /// The configured interface's kernel name, or the empty string when
    /// none is set — which the status panel already knows how to report.
    fn interface(&self) -> String {
        interface_of(&self.settings.lock().unwrap().config)
    }

    /// This machine's settings as they stand.
    pub fn config(&self) -> Config {
        self.settings.lock().unwrap().config.clone()
    }

    /// This machine's NMOS node, for whatever is serving it (`main`) and
    /// for anything that has a sender to advertise.
    pub fn node(&self) -> Arc<Node> {
        Arc::clone(&self.node)
    }

    /// This machine's node service, for the server that routes to it and
    /// the poller that expires its leases.
    pub fn node_service(&self) -> Arc<Service> {
        Arc::clone(&self.node_service)
    }

    /// Brings this machine's PTP follower into line with `config`
    /// (ADR 0030 §2 — a top-level switch like NMOS).
    ///
    /// Idempotent, and called from two places for one reason: at startup
    /// (`startup::bring_up_ptp`) and again whenever the operator saves
    /// settings, so the toggle on the page is the toggle on the machine.
    /// Applying unchanged settings leaves the running follower alone, so
    /// a save about something else never costs a sender its clock.
    ///
    /// Does nothing until the binary has armed the supervisor, which is
    /// what keeps a test's `App` from opening a PTP socket.
    pub fn apply_ptp_settings(&self, config: &Config) -> lunalux_node_service::PtpStatus {
        // The scanner's fallback network, so a scan works before anybody
        // has named a PTP link (ADR 0030 §9 — not knowing the domain is
        // the state *before* PTP is configured).
        self.node_service
            .set_media_interface(config.interface(None).as_deref());
        self.node_service.ptp().apply(
            &lunalux_node_service::PtpSettings {
                enabled: config.ptp.enabled,
                interface: config.ptp.interface.clone(),
                domain: config.ptp.domain,
            },
            config.interface(None).as_deref(),
        )
    }

    /// Stops this machine's PTP follower and unlinks its shared clock.
    ///
    /// Called on the way out of a *deliberate* quit, for the same reason
    /// [`App::leave_registry`] is: `std::process::exit` runs no
    /// destructors, so without this a clean quit would leave the region
    /// behind and look to every reader exactly like a crash. Readers
    /// survive that — a region nobody is writing reads as stale, and a
    /// sender refuses on it — but "I switched it off" and "it died"
    /// should not be the same event.
    pub fn stop_ptp(&self) {
        self.node_service.ptp().stop();
    }

    /// What this machine's clock is doing, for the page and the status
    /// panel (ADR 0030 §8).
    pub fn ptp_status(&self) -> lunalux_node_service::PtpStatus {
        self.node_service.ptp().status()
    }

    /// Adopts the directory this machine looks at the network through, and
    /// starts the controller on top of it.
    ///
    /// The directory is built by the caller rather than here because which
    /// network to browse — or that there is none, and why
    /// ([`NodeDirectory::not_looking`]) — is a startup decision about this
    /// machine's NMOS link, made once in `crate::startup` beside the
    /// matching decision about where the node itself is served (ADR 0020).
    ///
    /// Separate from construction on purpose: browsing is a thing the
    /// running tool does, not a thing every `App` in a test does.
    pub fn spawn_discovery(self: &Arc<Self>, directory: NodeDirectory) {
        let directory = Arc::new(directory);
        let connections = Arc::new(Connections::start(Arc::clone(&directory)));
        // A tile an app shows is named the way this view names its sender
        // (MV-18). Weak: the service must not keep the controller alive.
        let view = Arc::downgrade(&connections);
        self.node_service
            .name_senders(move |id| view.upgrade().and_then(|view| view.sender_name(id)));
        *self.connections.lock().unwrap() = Some(connections);
        *self.discovery.lock().unwrap() = Some(directory);
    }

    /// Keeps this machine's node on a registry, for as long as this `App`
    /// lives (N-04).
    ///
    /// Separate from construction for the same reason
    /// [`App::spawn_discovery`] is: a test that builds an `App` must not
    /// start browsing the developer's network or posting this machine to
    /// whatever registry happens to be on it.
    pub fn spawn_registrar(self: &Arc<Self>, registrar: Registrar) {
        *self.registrar.lock().unwrap() = Some(Arc::new(registrar));
    }

    /// Records that this machine is serving its own registry, and where.
    ///
    /// Called once by `bring_up_nmos`. The page reads it to say so plainly:
    /// a machine that hosts the registry and a machine that merely found
    /// one look identical in every other field, and an operator should not
    /// have to infer which they are looking at from a port number.
    pub fn set_hosted_registry(&self, address: Option<SocketAddr>) {
        *self.hosted_registry.lock().unwrap() = address;
    }

    /// Where this machine is serving its own registry, or `None` — which is
    /// the ordinary answer, because hosting one is off by default
    /// (ADR 0023).
    pub fn hosted_registry(&self) -> Option<SocketAddr> {
        *self.hosted_registry.lock().unwrap()
    }

    /// Takes this machine off its registry now, and waits for that to
    /// happen.
    ///
    /// A **planned** exit calls this. It exists because the process leaves
    /// by `std::process::exit`, which runs no destructors — so the
    /// registrar's own `Drop`, which is what deregisters, would never
    /// fire, and a deliberate quit would look to every controller exactly
    /// like this machine crashing: present for another garbage-collection
    /// window, offering routes to an API that has gone.
    ///
    /// Bounded inside the registrar (its deregistration gives up rather
    /// than hanging on a registry that has itself gone away), so a quit
    /// cannot be held up by the network. Doing nothing is correct when
    /// there was no registrar: there is nothing to leave.
    pub fn leave_registry(&self) {
        drop(self.registrar.lock().unwrap().take());
    }

    /// Everything a deliberate quit owes the network before the process
    /// goes (R-43): off the registry, and the machine's clock taken down.
    /// `/api/shutdown`, the Mac app's Quit and a termination signal
    /// (`systemctl stop`, an upgrade, a removal) all end through here, so
    /// none of them looks like a crash to a controller.
    pub fn shut_down(&self) {
        self.leave_registry();
        self.stop_ptp();
    }

    /// What this engine has on air right now: the rows sending and the
    /// slots showing something. What "Quit LunaLux" asks about before it
    /// stops them (R-43); empty means nothing would go dark.
    pub fn on_air(&self) -> OnAir {
        let mut sending: Vec<String> = self
            .sender_rows()
            .into_iter()
            .filter(|row| self.demo_sending_named(&row.name))
            .map(|row| row.name)
            .collect();
        // A generator whose row was deleted a moment ago still puts packets
        // on the wire (see `any_demo_sending`).
        if sending.is_empty() && self.any_demo_sending() {
            sending.push("a test pattern".to_string());
        }
        let receiving = self
            .slots()
            .into_iter()
            .filter(|slot| slot.source != SlotSource::Empty)
            .map(|slot| slot.name)
            .collect();
        OnAir { sending, receiving }
    }

    /// What to tell the operator about this machine's registration.
    ///
    /// The default — [`RegistrationState::NoRegistry`] — is what an `App`
    /// with no registrar reports, and it is the honest answer for both
    /// cases that produce one: nothing is looking, and nothing is
    /// registered. It reads as "this machine is discoverable directly",
    /// which is true whether or not a registrar was ever started.
    pub fn registration_status(&self) -> RegistrationStatus {
        match self.registrar.lock().unwrap().as_ref() {
            Some(registrar) => registrar.status(),
            None => RegistrationStatus::default(),
        }
    }

    /// The NMOS nodes on this network, as the page shows them. Empty and
    /// unsupported-looking until [`App::spawn_discovery`] has been called.
    pub fn discovered(&self) -> Directory {
        let mut directory = match self.discovery.lock().unwrap().as_ref() {
            Some(directory) => directory.directory(),
            None => Directory::default(),
        };
        // R-33: when the node never came up, `directory.message` is
        // whatever `nmos_link` said at startup — never revised, because
        // `NodeDirectory::not_looking` starts no thread to revise it. Once
        // the settings as saved would resolve a link the node was not
        // built with, that frozen reason is stale, so this machine's own
        // status carries the fresh one instead of repeating what was wrong
        // with a setting that has since been fixed.
        if self.nmos_would_start_now() {
            directory.message = self.nmos_restart_note();
        }
        directory
    }

    /// Stops remembering, probing and showing a node that has gone quiet
    /// (R-25).
    ///
    /// The operator's answer to a row about a box that has genuinely left
    /// the bench: it is dismissed rather than nagged about forever. If the
    /// network advertises it again it comes back, because a box that has
    /// actually returned is not one anybody is being nagged about.
    pub fn forget_node(&self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("No device was named.".to_string());
        }
        match self.discovery.lock().unwrap().as_ref() {
            Some(directory) => {
                directory.forget(name);
                Ok(format!("Forgot \"{name}\"."))
            }
            None => Err("LunaLux is not looking for devices on this network.".to_string()),
        }
    }

    /// What is routed where, as the Connections panel shows it. Empty
    /// until [`App::spawn_discovery`] has been called.
    pub fn routing(&self) -> Routing {
        let mut routing = match self.connections.lock().unwrap().as_ref() {
            Some(connections) => connections.routing(),
            None => Routing::default(),
        };
        // Attached here rather than inside the controller because only
        // the App knows both halves: the address this machine's node was
        // built with, and the one its interface has now.
        routing.self_note = self.stale_address_note();
        routing.network_note = self.network_split_note();
        // R-33: once `self_note` already says the node would start on a
        // restart, `routing.message` — the reason discovery gave for not
        // running, fixed once when the node could not come up at all and
        // never revisited — is stale, and would either repeat the same
        // fact in different words or name whatever the *old* setting got
        // wrong. `self_note` is the fresh half of this machine's own
        // story; here it is also the only half shown.
        if self.nmos_would_start_now() {
            routing.message = None;
        }
        // N-11: this machine's own sources, read again now rather than as
        // they were at the controller's last walk up to five seconds ago —
        // it is this node, in this process, so asking costs nothing. A row
        // whose generator died a moment ago reads as idle, and whatever it
        // was feeding reads as no signal, on the page's next poll.
        for node in routing.nodes.iter_mut().filter(|node| node.is_self) {
            for source in node.devices.iter_mut().flat_map(|d| d.sources.iter_mut()) {
                if let Some(sending) = self.own_sender_sending(&source.id) {
                    source.sending = Some(sending);
                }
            }
        }
        // N-13: and this machine's own receivers, judged by what they
        // report arriving rather than by what their sources claim — the
        // only judgment that sees a patched receiver getting nothing.
        let reports: HashMap<String, lunalux_node_service::ReceiverReport> = self
            .node_service
            .receiver_reports()
            .into_iter()
            .filter_map(|(key, report)| Some((self.node().receiver_id(&key)?.to_string(), report)))
            .collect();
        crate::connections::judge_from_receivers(&mut routing, &reports);
        crate::connections::judge_signal(&mut routing);
        routing
    }

    /// Whether this machine's own sender `id` says it is sending, off its
    /// IS-05 `active` document. [`Node::read`], so a read from the page
    /// never carries out an activation that is due (N-09).
    fn own_sender_sending(&self, id: &str) -> Option<bool> {
        let answer = self.node().read(&format!(
            "/x-nmos/connection/v1.1/single/senders/{id}/active"
        ));
        if answer.status != 200 {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(&answer.body)
            .ok()?
            .get("master_enable")?
            .as_bool()
    }

    /// Which network NMOS discovery runs on and which one carries video,
    /// said once for the whole panel rather than once per row.
    fn network_split_note(&self) -> Option<String> {
        let config = self.config();
        network_split_note(
            config.node_interface().as_deref(),
            config.interface(None).as_deref(),
        )
    }

    /// Whether this machine is telling the network an address it no longer
    /// has, and what to do about it (R-24).
    ///
    /// The node's `href`, every sender's `manifest_href` and the generated
    /// `LunaLux (<address>)` label are all built from the media
    /// interface's address at startup, and `interfaces/configuration.md`
    /// ratifies that they stay that way for the life of the process. That
    /// is a sound rule for an operator editing a setting — and it was
    /// written before anybody unplugged a Thunderbolt adapter, which puts
    /// a machine in the same state with nobody editing anything: the NIC
    /// comes back on a different DHCP lease and this node goes on
    /// publishing URLs to an address that is not here any more. A
    /// controller finds the node (the mDNS registration carries no
    /// address of ours — the daemon publishes this machine's own hostname
    /// and re-publishes it when a NIC returns, so *that* half heals
    /// itself), reads `/self`, and is handed somewhere to go that has
    /// nothing at the other end.
    ///
    /// So this says so. It does not re-address anything: that would be
    /// changing a ratified contract, which is the architect's to change.
    ///
    /// `None` — the normal answer — when the address still holds,
    /// including a node that has stayed on `localhost` throughout: it was
    /// never advertised, so there is nothing out there to correct. A node
    /// that *started* on `localhost` and has since gained a real address
    /// still gets a note (R-28) — nobody heard about the address it
    /// started with, but a restart is still what an operator needs to be
    /// told to do.
    pub fn stale_address_note(&self) -> Option<String> {
        let config = self.config();
        stale_address_note(
            &self.node_address,
            &crate::node::host(&config),
            // The NMOS link, since that is the interface whose address the
            // node was built with (ADR 0020). On a single-NIC machine it
            // is the same name the media setting holds.
            &config.node_interface().unwrap_or_default(),
        )
    }

    /// Whether this machine's node did not come up at startup and the
    /// settings as saved would let it start now (R-33) — see
    /// [`nmos_would_start_now`]. Exposed on its own, apart from the
    /// sentence it implies, for callers that only need the fact:
    /// [`App::discovered`] and [`App::routing`] use it to stop repeating a
    /// startup-time reason that a later save has made stale.
    fn nmos_would_start_now(&self) -> bool {
        nmos_would_start_now(&self.node_address, &crate::node::host(&self.config()))
    }

    /// R-33's one sentence for Settings and `/api/status`: `None` when the
    /// node is running, or when it is not running for a reason the
    /// settings as saved have not fixed — that path already has its own
    /// answer, from `Config::problems` or `nmos_link` itself.
    pub fn nmos_restart_note(&self) -> Option<String> {
        if !self.nmos_would_start_now() {
            return None;
        }
        Some(restart_to_start_note(
            &self.config().node_interface().unwrap_or_default(),
        ))
    }

    /// Points a receiver on one node at a sender on another — the whole
    /// point of the controller, and the one operation in LunaLux where
    /// neither end was typed by anybody.
    ///
    /// `follow_audio: false` routes the picture alone (UI-06).
    pub fn patch_connection(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
        follow_audio: bool,
    ) -> Result<String, String> {
        let local_media = self.local_media();
        self.connections()?.patch(
            from_node,
            sender_id,
            to_node,
            receiver_id,
            &local_media,
            follow_audio,
        )
    }

    /// Whether this machine's own media interface can receive multicast
    /// right now, and why not when it cannot (R-26).
    ///
    /// Read live rather than cached, the same way a Save's reachability
    /// check is: a patch is an infrequent, deliberate click, not a
    /// per-packet decision, so there is nothing to be gained by making
    /// this any less current than the interface actually is at the
    /// moment somebody presses the button.
    fn local_media(&self) -> LocalMedia {
        let config = self.config();
        let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
        local_media(config.interface(None).as_deref(), &interfaces)
    }

    /// Switches a receiver off, from the Connections panel.
    pub fn unpatch_connection(&self, node: &str, receiver_id: &str) -> Result<String, String> {
        self.connections()?.unpatch(node, receiver_id)
    }

    /// The controller, or a sentence saying why there is not one. Not
    /// having looked for devices yet is a state a page can reach by being
    /// quick, so it gets an answer rather than a panic.
    fn connections(&self) -> Result<Arc<Connections>, String> {
        self.connections
            .lock()
            .unwrap()
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| {
                "LunaLux is not looking for devices on this network, so there is nothing to \
                 route yet."
                    .to_string()
            })
    }

    /// This machine's viewer slots, as the Viewer tab draws them: what
    /// each one is called here, what it is called to everybody else, and
    /// what — if anything — it is showing.
    ///
    /// Built from the settings rather than from the node, so a slot the
    /// operator has just named appears immediately and in the order they
    /// listed it; the node is then asked what each one is *doing*. A slot
    /// with no answer from either is empty, which is a state worth drawing
    /// rather than an absence (ADR 0018: the destination stands whether or
    /// not a window is open).
    pub fn slots(&self) -> Vec<SlotState> {
        let declared = crate::slots::declared(&self.config(), &self.machine_label);
        let routed: HashMap<String, ReceiverChange> = self
            .node()
            .receiver_states()
            .into_iter()
            .map(|state| (state.key.clone(), state))
            .collect();
        let notes = self.receiver_notes();
        let now = std::time::Instant::now();
        let viewers = self.viewers.lock().unwrap();

        declared
            .into_iter()
            .map(|slot| {
                let window = viewers.state(&slot.name, now);
                // Which door this arrived through. NMOS is the authority
                // on itself: if a controller has this receiver enabled,
                // that is what the window is showing, whatever else was
                // pointed at it earlier.
                let filled_by_nmos = routed.get(&slot.key).is_some_and(|r| r.receiving);
                // A route the window could not show is no longer received,
                // and is not this machine's own picture either.
                let source = match (filled_by_nmos, window.feed.map(|feed| feed.via)) {
                    (true, _) => SlotSource::Nmos,
                    (false, Some(Via::Manual)) => SlotSource::Manual,
                    (false, _) => SlotSource::Empty,
                };
                SlotState {
                    label: slot.label,
                    source,
                    window_open: window.open,
                    problem: window.problem,
                    note: notes
                        .iter()
                        .find(|(who, _)| *who == slot.name)
                        .map(|(_, note)| note.clone()),
                    name: slot.name,
                }
            })
            .collect()
    }

    /// Puts a stream the operator already has in hand into a named slot —
    /// the manual door, and the reason a slot is not merely an NMOS
    /// receiver.
    ///
    /// The brief's *"one slot, two doors, same window tile"*: this and an
    /// IS-05 activation both end up in [`App::start_watch_sdp`] under the
    /// slot's name, so the tile, the Watch list and the slot card are one
    /// thing seen from three places. Whatever the slot was showing stops
    /// first, because pointing a tile somewhere else is a stop and a
    /// start.
    ///
    /// No device is consulted, which is the whole point of the manual
    /// path (`goals/app-family.md`: manual paths are permanent
    /// first-class features): the receiving half of a two-machine test has
    /// no box in the chain at all.
    pub fn show_in_slot(&self, slot: &str, sdp: &str) -> Result<String, String> {
        let slot = self.find_slot(slot)?;
        // Understood before anything is stopped: text no viewer could open
        // must not cost the operator the picture that was already there.
        pasted_source(Some(&slot.name), sdp)?;
        self.feed_slot(
            &slot.name,
            Some(Feed {
                sdp: sdp.to_string(),
                via: Via::Manual,
            }),
        );
        self.note_receiver(&slot.name, None);
        Ok(format!("{} is showing the stream you gave it.", slot.name))
    }

    /// Empties a slot, whichever door filled it.
    ///
    /// Its window, if it has one, stays open and shows NO SIGNAL (V-05):
    /// only the operator closes a window. The receiver goes inactive rather
    /// than being deleted (ADR 0018), so the slot is still a destination a
    /// controller can route to a second later.
    pub fn clear_slot(&self, slot: &str) -> Result<String, String> {
        let slot = self.find_slot(slot)?;
        let stopped = self.feed_slot(&slot.name, None);
        let deactivated = self.node().receiver_closed(&slot.key);
        self.note_receiver(&slot.name, None);
        if !stopped && !deactivated {
            return Err(format!("{} is not showing anything.", slot.name));
        }
        Ok(format!("{} is empty again.", slot.name))
    }

    /// Shows `feed` in `slot`'s window from now on, or NO SIGNAL — and
    /// opens a window for it if it has a picture and no window (M6-04's
    /// "routing opens the window", kept as the controller convenience).
    /// `true` if that changed what the slot shows.
    fn feed_slot(&self, slot: &str, feed: Option<Feed>) -> bool {
        self.feed_slot_then(slot, feed, Opening::Now)
    }

    /// [`App::feed_slot`], saying when a window it needs may open.
    fn feed_slot_then(&self, slot: &str, feed: Option<Feed>, opening: Opening) -> bool {
        let now = std::time::Instant::now();
        let (changed, open) = {
            let mut viewers = self.viewers.lock().unwrap();
            let changed = viewers.set_feed(slot, feed, now);
            let open = opening == Opening::Now && viewers.take_open(slot, now);
            (changed, open)
        };
        if open {
            self.open_window(slot);
        }
        changed
    }

    /// Starts a window for `slot`, which [`Viewers::take_open`] has
    /// already reserved for this caller. Never with the viewers lock held:
    /// finding the binary can mean building it.
    fn open_window(&self, slot: &str) {
        let interface = self.interface();
        let mut args = vec![
            "--slot".to_string(),
            slot.to_string(),
            "--engine-port".to_string(),
            self.page_port.to_string(),
        ];
        if !interface.is_empty() {
            args.push("--iface".to_string());
            args.push(interface);
        }
        let last_words: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let heard = Arc::clone(&last_words);
        let said_by = slot.to_string();
        let on_stderr: crate::launcher::LineSink = Arc::new(move |line: String| {
            lunalux_log::say!("lunalux-bench: {said_by}'s window: {line}");
            *heard.lock().unwrap() = Some(line);
        });
        match self.launcher.spawn(
            crate::launcher::Binary::Viewer,
            &args,
            on_stderr,
            crate::launcher::ignore(),
        ) {
            Ok(process) => self
                .viewers
                .lock()
                .unwrap()
                .started(slot, process, last_words),
            Err(problem) => {
                self.viewers.lock().unwrap().could_not_start(slot);
                self.node().receiver_closed(&crate::slots::key_for(slot));
                self.note_receiver(
                    slot,
                    Some(format!("{slot}'s window could not be opened: {problem}")),
                );
            }
        }
    }

    /// A window that is opening from the app icon and needs a slot to be
    /// (V-05): the first slot with no window, or — when every slot has one
    /// — a new slot with the next free `Viewer N` name, added to this
    /// machine's settings and advertised at once.
    ///
    /// ADR 0033 §2's "an app icon is a request to the engine to create a
    /// node", for the node Bench hosts today. The window that asked is the
    /// slot's window from this moment.
    pub fn open_viewer(&self, pid: u32) -> Result<ViewerAnswer, String> {
        let config = self.config();
        let declared = config.viewer_slots();
        let now = std::time::Instant::now();
        // Chosen and claimed under one lock, so two windows opened in the
        // same instant are two slots rather than one slot and a refusal.
        let free = {
            let mut viewers = self.viewers.lock().unwrap();
            let free = viewers.free_slot(&declared, now).cloned();
            if let Some(name) = &free {
                viewers.claim(name, pid, now);
            }
            free
        };
        let name = match free {
            Some(name) => name,
            None => {
                let name = viewers::next_name(&declared);
                let mut slots = declared.clone();
                slots.push(name.clone());
                self.set_viewer_slots(slots)?;
                name
            }
        };
        self.ask_viewer(&name, pid, None, None)
    }

    /// A slot's window asking what to show — and, by asking, saying it is
    /// still open (V-05). `problem` is what it could not do with the last
    /// answer, if anything.
    ///
    /// `counters` is what the window's stream has delivered so far (N-13):
    /// `None` from a window too old to say, `Some(None)` from one receiving
    /// nothing. The slot's receiver reports what they add up to.
    pub fn ask_viewer(
        &self,
        name: &str,
        pid: u32,
        problem: Option<String>,
        counters: Option<Option<lunalux_node_service::Counters>>,
    ) -> Result<ViewerAnswer, String> {
        let slot = self.find_slot(name)?;
        let now = std::time::Instant::now();
        let answer = self
            .viewers
            .lock()
            .unwrap()
            .ask(&slot.name, pid, problem.clone(), now);
        if answer.claimed == Claimed::Yours {
            if let Some(counters) = counters {
                let report = {
                    let mut meters = self.viewer_meters.lock().unwrap();
                    let meter = meters.entry(slot.key.clone()).or_default();
                    meter.sample(now, counters);
                    meter.report(now)
                };
                self.node_service.report_receiver(&slot.key, report);
            }
            if let Some(problem) = problem {
                // A picture this window was given and cannot show is not
                // being received, whatever the activation said. The feed
                // stays, so the window keeps saying why rather than trying
                // the same description again every half second.
                self.node().receiver_closed(&slot.key);
                self.note_receiver(
                    &slot.name,
                    Some(format!(
                        "{} could not show what it was given: {problem}",
                        slot.name
                    )),
                );
            }
        }
        Ok(ViewerAnswer {
            name: slot.name,
            label: slot.label,
            answer,
        })
    }

    /// A slot's window closing. Only the window that holds the slot can let
    /// it go; the next status tick then does what a closed window means.
    pub fn release_viewer(&self, name: &str, pid: u32) -> bool {
        self.viewers.lock().unwrap().release(name.trim(), pid)
    }

    /// Renames a slot from its own window (V-05). The window keeps its
    /// place on the operator's desk, and the settings list keeps the slot's
    /// place in the order.
    ///
    /// A new name is a new destination to the network, exactly as a rename
    /// in Settings has been since M6-08: the node's identity is keyed by
    /// the name, so a route to the old name does not follow and the window
    /// shows NO SIGNAL until something is routed to the new one. The old
    /// name's identity stays on file, so naming it back restores it.
    pub fn rename_viewer(&self, name: &str, to: &str, pid: u32) -> Result<ViewerAnswer, String> {
        let slot = self.find_slot(name)?;
        let to = to.trim().to_string();
        if to == slot.name {
            return self.ask_viewer(&slot.name, pid, None, None);
        }
        let config = self.config();
        let mut slots = config.viewer_slots();
        if slots.contains(&to) {
            return Err(format!(
                "There is already a viewer called \"{to}\" on this machine."
            ));
        }
        if let Some(place) = slots.iter_mut().find(|other| **other == slot.name) {
            *place = to.clone();
        }
        // Checked before anything moves, so a name the settings file would
        // refuse leaves the window and the slot exactly as they were.
        check_slot_list(&slots)?;
        self.viewers.lock().unwrap().rename(&slot.name, &to);
        self.note_receiver(&slot.name, None);
        self.set_viewer_slots(slots)?;
        self.ask_viewer(&to, pid, None, None)
    }

    /// Asks for a window for a slot that has none, from the page (V-05).
    pub fn open_slot_window(&self, name: &str) -> Result<String, String> {
        let slot = self.find_slot(name)?;
        let now = std::time::Instant::now();
        let open = {
            let mut viewers = self.viewers.lock().unwrap();
            if !viewers.want_window(&slot.name, now) {
                return Err(format!("{}'s window is already open.", slot.name));
            }
            viewers.take_open(&slot.name, now)
        };
        if open {
            self.open_window(&slot.name);
        }
        Ok(format!("Opening {}.", slot.name))
    }

    /// Writes a new list of viewer slots and advertises it — the narrow
    /// save a window opening or being renamed needs.
    ///
    /// Not [`App::save_settings`], for the reason [`App::set_logging`]
    /// is not: that one refuses while a test runs or a pattern sends,
    /// because a Save can change what this machine *is*. Opening a TV on
    /// the desk changes nothing a running test measures, and an operator
    /// who opens one mid-run must not be told no.
    fn set_viewer_slots(&self, slots: Vec<String>) -> Result<(), String> {
        check_slot_list(&slots)?;
        let config = {
            let mut settings = self.settings.lock().unwrap();
            let mut config = settings.config.clone();
            config.viewer.slots = slots;
            config.write(&self.config_path).map_err(|e| e.to_string())?;
            settings.config = config.clone();
            config
        };
        self.reshape_slots(&config);
        Ok(())
    }

    /// The declared slot of this name, or a sentence saying it is not one
    /// of this machine's.
    ///
    /// Every slot action goes through here so that nothing can open a
    /// window for a destination this machine does not advertise — the
    /// local half of ADR 0018's rule that slots are configured, not
    /// conjured.
    fn find_slot(&self, name: &str) -> Result<crate::slots::Slot, String> {
        let name = name.trim();
        crate::slots::declared(&self.config(), &self.machine_label)
            .into_iter()
            .find(|slot| slot.name == name)
            .ok_or_else(|| {
                format!(
                    "There is no viewer slot called \"{name}\" on this machine. Name one in \
                     Settings first."
                )
            })
    }

    /// Re-declares this machine's destinations after a Save.
    ///
    /// The acceptance criterion M6-08 exists for: reshape from two slots
    /// to four and the node advertises four, without a restart and without
    /// the two kept names changing identity. Unlike the node's own label
    /// and address — which are frozen for the session, because a node that
    /// moves mid-session is a different node to everything watching — the
    /// slots *are* resources on that node, and `ver_rcv` is the counter
    /// that exists to announce them changing.
    ///
    /// A slot that has gone stops showing whatever it had first: a window
    /// belonging to a destination this machine no longer offers is a
    /// window nothing can close.
    fn reshape_slots(&self, config: &Config) {
        let kept: Vec<String> = config.viewer_slots();
        // What this machine was offering a moment ago is read off the
        // *node*, not off the settings: by the time a save gets here the
        // new configuration is already in place, so the settings can no
        // longer say what is being replaced. The node still can — it is
        // what the network has been looking at.
        let gone: Vec<String> = self
            .node()
            .receiver_states()
            .iter()
            .filter_map(|state| crate::slots::name_of_key(&state.key))
            .filter(|name| !kept.iter().any(|k| k == name))
            .map(str::to_string)
            .collect();
        for name in gone {
            // Its window, if this machine started it, goes with it; one the
            // operator opened is told it no longer has a slot the next
            // time it asks, and closes (V-05).
            self.viewers.lock().unwrap().forget(&name);
            self.note_receiver(&name, None);
        }
        crate::node::declare_slots(&self.node(), config, &self.machine_label);

        // The same reshape on the sending side (ADR 0024). A row the
        // operator has just deleted takes its NMOS sender with it, and its
        // generator has to go too: a `lunalux-pattern` still running for a
        // row with no card and no advertised sender is packets on the wire
        // that nothing on this machine admits to sending.
        let kept: Vec<String> = config.sender_rows();
        let gone: Vec<String> = self
            .node()
            .sender_states()
            .iter()
            .filter_map(|state| crate::pattern_sender::name_of_key(&state.key))
            .filter(|name| !kept.iter().any(|k| k == name))
            .map(str::to_string)
            .collect();
        for name in gone {
            self.stop_demo_named(&name);
            self.started.forget(&name);
        }
        // The group this machine sends on may have moved, and the sender's
        // declared transport file has to move with it or a controller
        // routes from an address nothing will ever arrive at.
        crate::pattern_sender::declare(&self.node(), config, &self.machine_label);
    }

    /// Carries out one change to one of this machine's own receivers: opens
    /// a viewer window, retargets it, or closes it.
    ///
    /// ADR 0018's whole point — *"an IS-05 PATCH on such a receiver causes
    /// Bench to open (or retarget) a viewer window with the patched
    /// transport parameters"* — and it goes through the same launcher path
    /// R-19 fixed and the Watch panel already uses. A retarget is a stop
    /// and a start, because that is what pointing a window somewhere else
    /// is.
    ///
    /// Failure is reported *back into NMOS*: the receiver is marked as no
    /// longer receiving, so a controller reading `active` a moment later
    /// sees the truth rather than an activation that claimed to work. The
    /// sentence is kept for the page as well, because "master_enable went
    /// false again" is not something an operator can act on.
    pub fn apply_receiver_change(&self, change: &ReceiverChange) {
        self.apply_receiver_change_then(change, Opening::Now);
    }

    /// [`App::apply_receiver_change`], for a change the status tick found
    /// rather than one a controller just made — a route put back after a
    /// restart (N-07) or a scheduled one coming due. A window it needs
    /// opens on the tick's own schedule, which waits out
    /// [`viewers::STARTUP_GRACE`] so a window that outlived the last Bench
    /// claims its slot before a second is opened for it (V-05).
    fn apply_receiver_change_then(&self, change: &ReceiverChange, opening: Opening) {
        // Not every receiver on this node is Bench's. An application that
        // registered one through the node service owns its activations, and
        // they go to it rather than here (ADR 0022) — the routing split,
        // done once at the top of both paths a change can arrive by (an
        // IS-05 request, and the poller below finding a scheduled one due).
        if self.node_service.claim_receiver_change(change) {
            return;
        }
        // Everything this machine says to its own operator about a slot
        // uses the name they gave it, not the qualified label a controller
        // elsewhere reads (`crate::slots`). A receiver that is not one of
        // our slots is not ours to open a window for.
        let Some(slot) = crate::slots::name_of_key(&change.key).map(str::to_string) else {
            return;
        };
        match self.show_receiver(&slot, change, opening) {
            Ok(note) => self.note_receiver(&slot, note),
            Err(problem) => {
                // The window did not open, so this machine is not
                // receiving, whatever the activation said.
                self.node().receiver_closed(&change.key);
                self.note_receiver(&slot, Some(problem));
            }
        }
    }

    fn show_receiver(
        &self,
        slot: &str,
        change: &ReceiverChange,
        opening: Opening,
    ) -> Result<Option<String>, String> {
        // Unrouted: the window stays and shows NO SIGNAL (V-05).
        if !change.receiving {
            self.feed_slot(slot, None);
            return Ok(None);
        }
        let Some(sdp) = &change.sdp else {
            self.feed_slot(slot, None);
            // Transport parameters alone say which group to join and
            // nothing about what is in it, and a 2110 receiver cannot size
            // a picture it has not been told the shape of. This is a real
            // limitation, said plainly rather than shown as an empty window.
            return Err(format!(
                concat!(
                    "{} was routed to {}, but no stream description came with it, so LunaLux ",
                    "does not know what shape the picture is. Route it from a controller that ",
                    "sends the stream description.",
                ),
                slot,
                change
                    .destination
                    .as_ref()
                    .map(|(group, port)| format!("{group}:{port}"))
                    .unwrap_or_else(|| "nowhere in particular".to_string()),
            ));
        };
        if let Err(problem) = pasted_source(Some(slot), sdp) {
            // A description this machine cannot open is not something to
            // keep showing the old picture under: the controller has
            // re-pointed this receiver, and the slot follows.
            self.feed_slot(slot, None);
            return Err(problem);
        }
        // A route to a slot whose window is open changes its picture; to
        // one with no window, it opens one (M6-04, kept by V-05).
        self.feed_slot_then(
            slot,
            Some(Feed {
                sdp: sdp.clone(),
                via: Via::Nmos,
            }),
            opening,
        );
        Ok(Some(format!(
            "{} is showing {}.",
            slot,
            change
                .destination
                .as_ref()
                .map(|(group, port)| format!("{group}:{port}"))
                .unwrap_or_else(|| "the stream it was given".to_string())
        )))
    }

    fn note_receiver(&self, slot: &str, note: Option<String>) {
        let mut notes = self.receiver_notes.lock().unwrap();
        notes.retain(|(who, _)| who != slot);
        if let Some(note) = note {
            notes.push((slot.to_string(), note));
        }
    }

    /// What this machine's receivers are doing, in words — slot name and
    /// sentence, for the page.
    pub fn receiver_notes(&self) -> Vec<(String, String)> {
        self.receiver_notes.lock().unwrap().clone()
    }

    /// Carries out one change to one of this machine's own pattern
    /// senders: starts that row's generator, or stops it.
    ///
    /// M6-07, and the answer to *"shouldn't a patch event start a source
    /// sending as soon as it's needed?"* from the other side of the wire —
    /// a controller enabling this machine's sender makes real packets
    /// appear, with nobody having pressed Start here.
    ///
    /// A start that fails is reported back into NMOS the way a receiver's
    /// is: the sender is marked as not sending, so a controller reading
    /// `active` a moment later sees the truth rather than an activation
    /// that claimed to work.
    pub fn apply_sender_change(&self, change: &SenderChange) {
        if self.node_service.claim_sender_change(change) {
            return;
        }
        // Which row this is about. `None` is a sender on this node that
        // is not one of ours to start — nothing to do, and certainly
        // nothing to start on its behalf.
        let rows = self.sender_rows();
        let Some(row) = crate::pattern_sender::row_of_key(&rows, &change.key) else {
            return;
        };
        if !change.transmitting {
            self.stop_demo_named(&row.name);
            self.started.forget(&row.name);
            return;
        }
        // Already sending — an operator started it from the page a moment
        // ago, and a controller has now said the same thing. One row, one
        // stream; there is nothing to do but agree.
        if self.demo_sending_named(&row.name) {
            return;
        }
        // The row starts where it told the controller it would: the
        // destination in its own transport file, which after an operator
        // typed a group (UI-05) is that group rather than the range's.
        let mut request = crate::pattern_sender::request(row.index);
        request.destination = change
            .destination
            .as_ref()
            .and_then(|(group, port)| Some(SocketAddrV4::new(group.parse().ok()?, *port)));
        if let Err(problem) = self.start_demo(row.index, request) {
            self.node().sender_transmitting(&change.key, false);
            eprintln!(
                "lunalux-bench: a controller asked for {}: {problem}",
                row.label
            );
        }
    }

    /// Catches up with anything that happened without a request: a
    /// scheduled activation coming due, a viewer window an operator closed
    /// by hand, and a pattern sender that started or stopped from the page
    /// rather than from a controller.
    ///
    /// ADR 0018 again: *"closing the window sets the receiver inactive
    /// rather than deleting it — the receiver is a standing destination,
    /// not the window"*. Nothing tells us the window closed, so this is
    /// where it is noticed. The sender is the same shape of problem: the
    /// generator can die on its own, and a node still advertising it as
    /// sending would be lying to every controller watching.
    pub fn reconcile_receivers(&self) {
        // An application that has stopped renewing its lease has gone — a
        // crash and a `kill -9` look exactly like a half-open socket, which
        // is what a lease is for (ADR 0022 §5). Its resources come off the
        // node here, off the wire first, with their identities kept.
        for note in self.node_service.sweep() {
            lunalux_log::say!("lunalux-bench: {note}");
        }
        // Before the controller's restored activations below, so a row an
        // operator started comes back with the picture they chose; the
        // controller's restore then finds it sending and agrees.
        self.resume_started_rows();
        for change in self.node().due_activations() {
            self.apply_receiver_change_then(&change, Opening::OnTick);
        }
        for change in self.node().due_sender_activations() {
            self.apply_sender_change(&change);
        }
        // Only ever corrected *downwards*. Saying "it is sending" belongs
        // to the thing that started it (`crate::demo` says so the moment
        // the stream has a transport file), and a poll that also said it
        // could undo an activation recorded a moment ago whose generator
        // has not been spawned yet. What a poll is for is the opposite
        // case: a generator that died leaves the node claiming to send
        // something that is not on the wire.
        for row in self.sender_rows() {
            if !self.demo_sending_named(&row.name) {
                self.node().sender_transmitting(&row.key, false);
            }
        }
        // The windows (V-05): one the operator closed, one this machine
        // started that never opened, and slots owed a window.
        let now = std::time::Instant::now();
        let (happened, due) = {
            let mut viewers = self.viewers.lock().unwrap();
            let happened = viewers.tick(now);
            (happened, viewers.take_due(now))
        };
        for event in happened {
            match event {
                Happened::Closed { slot, was_showing } => {
                    let key = crate::slots::key_for(&slot);
                    if was_showing && self.node().receiver_closed(&key) {
                        self.note_receiver(
                            &slot,
                            Some(format!(
                                "{slot}'s window was closed, so nothing is being received there \
                                 now."
                            )),
                        );
                    }
                }
                Happened::Stopped { slot, why } => {
                    self.node().receiver_closed(&crate::slots::key_for(&slot));
                    self.note_receiver(&slot, Some(format!("{slot}'s window stopped: {why}")));
                }
                Happened::CouldNotOpen { slot, why } => {
                    self.node().receiver_closed(&crate::slots::key_for(&slot));
                    self.note_receiver(
                        &slot,
                        Some(match why {
                            Some(why) => format!("{slot}'s window could not open: {why}"),
                            None => format!("{slot}'s window could not open."),
                        }),
                    );
                }
            }
        }
        for slot in due {
            self.open_window(&slot);
        }
        self.forget_windowless_reports(now);
        self.forget_stale_watch_reports();
    }

    /// A slot whose window has gone reports nothing any more (N-13): what
    /// its window last said was true of a window, and there is none. The
    /// slot's receiver then goes back to being judged the old way — which,
    /// for a slot with no window, is that it is not receiving at all.
    fn forget_windowless_reports(&self, now: std::time::Instant) {
        let gone: Vec<String> = {
            let viewers = self.viewers.lock().unwrap();
            self.viewer_meters
                .lock()
                .unwrap()
                .keys()
                .filter(|key| {
                    crate::slots::name_of_key(key).is_none_or(|name| !viewers.state(name, now).open)
                })
                .cloned()
                .collect()
        };
        for key in gone {
            self.viewer_meters.lock().unwrap().remove(&key);
            self.node_service.clear_receiver_report(&key);
        }
    }

    /// A channel a Watch window is no longer showing reports nothing any
    /// more (N-14): the session ended, or the set of channels it shows
    /// changed underneath it (M4-14 restarts the one process rather than
    /// opening a second window on a re-pick). Mirrors
    /// `forget_windowless_reports` for viewer slots.
    fn forget_stale_watch_reports(&self) {
        let gone: Vec<String> = {
            let watch = self.watch.lock().unwrap();
            self.watch_meters
                .lock()
                .unwrap()
                .keys()
                .filter(|key| {
                    watch
                        .as_ref()
                        .is_none_or(|handle| handle.is_finished() || !handle.watches(key))
                })
                .cloned()
                .collect()
        };
        for key in gone {
            self.watch_meters.lock().unwrap().remove(&key);
            self.node_service
                .clear_receiver_report(&crate::utilization::watch_report_key(&key));
        }
    }

    /// This machine's node label — the `<host>` every name carries.
    pub fn machine_label(&self) -> &str {
        &self.machine_label
    }

    /// A standalone Watch window reporting what one of its channels is
    /// receiving (N-14) — `ask_viewer`'s counters idea, without a slot to
    /// claim: a Watch window already knows what to show, and only reports
    /// what arrived. `key` is the channel's own label
    /// ([`watch::WatchSource::label`]), the one [`Self::live_watch_sources`]
    /// gives out and the utilization sampler looks the report up by.
    ///
    /// Filed only while a live Watch session is actually showing this
    /// channel, so a stray report — an old process still running after
    /// Bench restarted, or one for a channel this session has since
    /// dropped — cannot be taken for this session's own.
    pub fn report_watch(&self, key: &str, counters: Option<lunalux_node_service::Counters>) {
        let showing = self
            .watch
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|handle| !handle.is_finished() && handle.watches(key));
        if !showing {
            return;
        }
        let now = std::time::Instant::now();
        let report = {
            let mut meters = self.watch_meters.lock().unwrap();
            let meter = meters.entry(key.to_string()).or_default();
            meter.sample(now, counters);
            meter.report(now)
        };
        self.node_service
            .report_receiver(&crate::utilization::watch_report_key(key), report);
    }

    /// What the live viewer session is showing, stream by stream — for the
    /// utilization page's receiver rows (TOOL-06). Empty when no viewer is
    /// open.
    pub fn live_watch_sources(&self) -> Vec<watch::WatchSource> {
        self.watch
            .lock()
            .unwrap()
            .as_ref()
            .filter(|handle| !handle.is_finished())
            .map(|handle| handle.sources())
            .unwrap_or_default()
    }

    /// The file the Settings panel reads from and writes to.
    pub fn config_path(&self) -> PathBuf {
        self.config_path.clone()
    }

    /// Starts the background poll that keeps the status panel live.
    ///
    /// Also starts the utilization sampler (TOOL-06) — here rather than
    /// beside this call, because both the CLI and the `.app` call this and
    /// R-23 is what happens when one of them is left to remember a second
    /// call.
    pub fn spawn_status_poller(self: &Arc<Self>) {
        crate::utilization::spawn(Arc::clone(self));
        let app = Arc::clone(self);
        std::thread::Builder::new()
            .name("bench-status".into())
            .spawn(move || loop {
                // The same loop notices a scheduled activation coming due
                // and a viewer window an operator closed by hand (M6-04):
                // both are things that happen to this machine's receivers
                // with no request to hang them off.
                //
                // Before the status poll, which can spend seconds waiting on
                // a converter that is not there: the first pass is the one
                // that puts back what was on air before a restart (N-07,
                // N-11), and every second of that is black on somebody's
                // output.
                app.reconcile_receivers();
                app.follow_host_clock();
                app.refresh_status();
                std::thread::sleep(POLL_INTERVAL);
            })
            .expect("a thread for the status poll");
    }

    /// Polls the device and the wire, then publishes the result.
    ///
    /// While anything is receiving the wire is left alone: joining the same
    /// group from a second socket adds work to the very kernel path the
    /// bench is measuring or showing on screen.
    pub fn refresh_status(&self) {
        let sample_arrival = !self.receiving.is_active();
        let (device, interface, send_destination, receive_source) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.device.clone(),
                interface_of(&settings.config),
                settings.config.send_destination(None),
                settings.config.receive_destination(None, None),
            )
        };
        let fresh = status::poll(
            &device,
            &interface,
            sample_arrival,
            send_destination,
            receive_source,
        );
        // L-01: the machine's own state, logged when it *changes* rather
        // than on every poll. A file repeating the same headline every
        // three seconds would bury the one line where the device stopped
        // answering, which is the line somebody reading this on another
        // machine is looking for.
        if lunalux_log::is_on() {
            let changed = {
                let current = self.status.lock().unwrap();
                current.headline != fresh.headline
                    || current.device_reachable != fresh.device_reachable
            };
            if changed {
                lunalux_log::event("bench_status")
                    .message(fresh.headline.clone())
                    .field("device_reachable", fresh.device_reachable)
                    .field("interface", fresh.interface_name.clone())
                    .field("interface_address", fresh.interface_address.clone())
                    .field("advice", fresh.advice.clone())
                    .emit();
            }
        }
        *self.status.lock().unwrap() = fresh;
    }

    pub fn status(&self) -> BenchStatus {
        self.status.lock().unwrap().clone()
    }

    /// Where evidence goes. Cloned rather than borrowed because the
    /// directory is a setting now and can change under a caller.
    pub fn results(&self) -> ResultsStore {
        self.settings.lock().unwrap().results.clone()
    }

    /// The streams this machine has saved. Cloned for the same reason
    /// [`App::results`] is: the directory is a setting and Save can move
    /// it while the tool is running.
    pub fn streams(&self) -> StreamLibrary {
        self.settings.lock().unwrap().streams.clone()
    }

    /// Every saved stream, each with what LunaLux understands it to be —
    /// so the list an operator picks from says `1920x1080p60 on
    /// 239.10.10.1:5004` next to the name they gave it, not the name
    /// alone.
    ///
    /// A saved file that no longer parses is *listed*, with the refusal
    /// where its description would be. Dropping it silently would leave an
    /// operator staring at a name they saved and cannot find.
    pub fn saved_streams(&self) -> Vec<(SavedStream, Result<Understood, String>)> {
        self.streams()
            .list()
            .into_iter()
            .map(|saved| {
                let understood = sdp_paste::understand(&quoted(&saved.name), &saved.sdp);
                (saved, understood)
            })
            .collect()
    }

    /// Keeps a pasted stream by name, once it is understood — the
    /// manual-mode equivalent of what a registry lists for free.
    ///
    /// The SDP is understood *before* it is written, so a name can never
    /// come to stand for text that turns out not to be a stream: the
    /// refusal arrives while the operator is still looking at what they
    /// pasted.
    pub fn save_stream(&self, name: &str, sdp: &str) -> Result<String, String> {
        let understood = sdp_paste::understand("the pasted SDP", sdp)?;
        let saved = self.streams().save(name, sdp)?;
        Ok(format!(
            "Saved \"{}\" — {}. It is a click away from now on, and it is a file at {}.",
            saved.name,
            understood.summary(),
            saved.path.display()
        ))
    }

    /// Forgets a saved stream.
    pub fn forget_stream(&self, name: &str) -> Result<String, String> {
        self.streams().remove(name)?;
        Ok(format!("Forgot \"{}\".", name.trim()))
    }

    /// Which source the values on the page came from.
    ///
    /// Today there is one honest answer — this machine's settings file —
    /// and saying it plainly is the point: an operator should never have
    /// to guess whether an address in front of them was typed by a person
    /// or answered by a registry. When M6 lands this becomes a real
    /// switch; today it is a label that tells the truth, including about
    /// the registry setting that exists and is not yet consulted.
    pub fn mode(&self) -> Mode {
        let config = self.config();
        Mode {
            registry_configured: config.registry.endpoint(),
            registration: self.registration_status(),
            saved_streams: self.streams().list().len(),
        }
    }

    /// The current or most recent run.
    pub fn run_state(&self) -> Option<RunState> {
        self.run
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.snapshot())
    }

    /// Starts a test. Refused while another is still going: two runs would
    /// share an interface and each would be measuring the other's load.
    pub fn start_run(&self, request: RunRequest) -> Result<(), String> {
        let Some(test) = catalog::find(&request.test_id) else {
            return Err(format!("There is no test called \"{}\".", request.test_id));
        };
        let mut current = self.run.lock().unwrap();
        if current.as_ref().is_some_and(|run| !run.is_finished()) {
            return Err("A test is already running — stop it first.".to_string());
        }
        let (device, interface, results, send_destination) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.device.clone(),
                interface_of(&settings.config),
                settings.results.clone(),
                settings.config.send_destination(None),
            )
        };
        let context = RunContext {
            device,
            interface_address: self.interface_address(),
            interface,
            results,
            receiving: self.receiving.clone(),
            launcher: Arc::clone(&self.launcher),
            send_destination,
            loopback_arrival_budget: self.loopback_arrival_budget,
        };
        *current = Some(run::spawn(context, test, request));
        Ok(())
    }

    pub fn stop_run(&self) {
        if let Some(run) = self.run.lock().unwrap().as_ref() {
            run.stop();
        }
    }

    /// The operator pressed Continue on a guided step.
    pub fn confirm_step(&self) {
        if let Some(run) = self.run.lock().unwrap().as_ref() {
            run.confirm();
        }
    }

    /// Switches a channel on or off by hand, from the status panel. Tests
    /// do this for themselves; this is for the operator who just wants the
    /// picture on.
    pub fn set_channel(&self, channel: &str, on: bool) -> Result<(), String> {
        let device = self.device();
        let sender = device
            .find_video_sender(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        device
            .set_transmitting(&sender, on)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        // The panel should show the change without waiting for the next
        // poll, and the device needs a moment before it is true.
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(())
    }

    /// Points the box's receiver for `channel` (e.g. `"SDI 1"`) at the
    /// stream the SDP file at `sdp_path` describes.
    ///
    /// Kept for the callers that have a *file* — what `lunalux-pattern
    /// --sdp-out <path>` writes, and what a test run produces — and reads
    /// as the same operation as [`App::patch_receiver`], which is where
    /// all the reasoning lives.
    pub fn patch_receiver_from_file(
        &self,
        channel: &str,
        sdp_path: &str,
    ) -> Result<String, String> {
        let sdp = std::fs::read_to_string(sdp_path)
            .map_err(|e| format!("Could not read {sdp_path}: {e}"))?;
        self.patch_receiver(channel, &quoted(sdp_path), &sdp)
    }

    /// Points the box's receiver for `channel` (e.g. `"SDI 1"`) at the
    /// stream `sdp` describes and switches it on — the M4 demo's "patch
    /// the box onto lunalux-pattern" step, driven from the panel instead
    /// of curl.
    ///
    /// `sdp` is the transport file's *text*, not a path: it may have come
    /// from a file `lunalux-pattern` wrote, from a stream this machine has
    /// saved, or straight out of an operator's clipboard, and none of
    /// those should be a different code path (R-03).
    ///
    /// Three things are checked *before* anything is sent to the box, and
    /// each refuses with one sentence naming what is missing rather than
    /// letting the device accept a patch that points it at nothing: the
    /// SDP parses and describes video LunaLux can size, it names a
    /// destination, and something is actually arriving there. That last
    /// check is the fix for the owner's reported gap — patching before
    /// `lunalux-pattern` has started, or after its `--duration` has
    /// expired, used to succeed silently and leave the box locked to a
    /// dead group with nothing in the UI saying so (M4-06).
    ///
    /// On success the box's `active` document is re-read and the resolved
    /// destination is returned so the caller can say e.g. "SDI 1 is now
    /// receiving 239.20.20.1:6000" — never a silent success.
    pub fn patch_receiver(&self, channel: &str, what: &str, sdp: &str) -> Result<String, String> {
        let device = self.device();
        let receiver = device
            .find_video_receiver(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;

        let understood = sdp_paste::understand(what, sdp)?;
        let destination = understood
            .format
            .destination
            .clone()
            .expect("understand() only succeeds with a destination");
        self.check_arriving(&destination)?;

        device
            .patch_receiver(&receiver, StreamSource::Sdp(sdp), true)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(self.confirm_patch(channel, &device, &receiver))
    }

    /// Switches a receiver off by hand, from the panel. Re-reads `active`
    /// afterwards and says so, the same honesty a successful patch gets.
    pub fn disconnect_receiver(&self, channel: &str) -> Result<String, String> {
        let device = self.device();
        let receiver = device
            .find_video_receiver(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        device
            .disconnect_receiver(&receiver)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(match device.receiver_active(&receiver) {
            Ok(state) if !state.enabled => format!("{channel} disconnected."),
            Ok(_) => format!(
                "{channel} was told to disconnect, but the device still reports it as \
                 receiving — check the box directly."
            ),
            Err(e) => format!(
                "{channel} was told to disconnect, but that could not be confirmed: {} {}",
                e,
                e.what_to_do()
            ),
        })
    }

    /// Joins `destination` briefly and refuses if nothing is there — the
    /// same technique (and threshold) `status::poll` uses, applied once
    /// before an action instead of on a recurring poll. Reused rather than
    /// re-derived: `arrival::sample`'s own docs are the reason an interface
    /// counter would read zero here even with video arriving at full rate.
    fn check_arriving(&self, destination: &Destination) -> Result<(), String> {
        let group: Ipv4Addr = destination.ip.parse().map_err(|_| {
            format!(
                "{} is not an address this machine can join.",
                destination.ip
            )
        })?;
        let interface = self.interface();
        let local = self.interface_address().ok_or_else(|| {
            if interface.is_empty() {
                "No network interface is chosen — set one in Settings.".to_string()
            } else {
                format!("This machine has no address on {interface} to listen with.")
            }
        })?;
        let arrival = arrival::sample(group, destination.port, local, PRE_PATCH_ARRIVAL_CHECK)
            .map_err(|e| format!("Could not check whether video is arriving: {e}"))?;
        if !arrival.is_arriving() {
            // Which wire was listened on is half the diagnosis (R-20): the
            // sender may be fine and this machine joined on the wrong NIC.
            return Err(format!(
                "Nothing is arriving on {}:{} via {interface} — is the sender still running, \
                 and is {interface} the interface the video is on?",
                destination.ip, destination.port
            ));
        }
        Ok(())
    }

    /// What to tell the operator once a patch has actually been sent: the
    /// box's own `active` document, read back — success or failure stated
    /// just as plainly (M4-06's "confirm and say so").
    fn confirm_patch(
        &self,
        channel: &str,
        device: &NmosClient<TcpTransport>,
        receiver: &Receiver,
    ) -> String {
        match device.receiver_active(receiver) {
            Ok(state) if state.enabled => match state.listening_to {
                Some(dest) => format!("{channel} is now receiving {dest}."),
                None => format!(
                    "{channel} was patched, but the device has not resolved a destination for \
                     it yet — check the box directly."
                ),
            },
            Ok(_) => format!(
                "{channel} was patched, but the device reports it is not receiving — check the \
                 box directly."
            ),
            Err(e) => format!(
                "{channel} was patched, but that could not be confirmed: {} {}",
                e,
                e.what_to_do()
            ),
        }
    }

    /// Adds `channel` to the picture on this machine's screen.
    ///
    /// One window shows every watched channel, so this restarts the single
    /// viewer with the larger set rather than opening a second one — see
    /// the `watch` field. Refused if that channel is already in the window;
    /// a Test run's own viewer (a visual check, a watched soak) lives in
    /// `run.rs` and is not tracked here, so the two do not contend with
    /// each other.
    pub fn start_watch(&self, channel: &str) -> Result<(), String> {
        self.add_watch_source(watch::WatchSource::Channel(channel.to_string()))
    }

    /// Open a viewer on SDP text the operator already has — pasted into
    /// the receiver panel, or a saved stream. No device is consulted at
    /// any point: the receiving half of a two-machine test has no box in
    /// the chain (TR-04), and "cannot reach the video device" was exactly
    /// the wrong answer to a stream whose description is already in hand.
    pub fn start_watch_sdp(&self, name: Option<&str>, sdp: &str) -> Result<(), String> {
        self.add_watch_source(pasted_source(name, sdp)?)
    }

    fn add_watch_source(&self, source: watch::WatchSource) -> Result<(), String> {
        let label = source.label().to_string();
        let mut slot = self.watch.lock().unwrap();
        let live = slot.as_ref().filter(|handle| !handle.is_finished());
        let mut sources = match live {
            Some(handle) => {
                if handle.watches(&label) {
                    return Err(format!("Already watching {label} — stop it first."));
                }
                handle.sources()
            }
            None => Vec::new(),
        };
        sources.push(source);
        self.replace_watch(&mut slot, Some(sources));
        Ok(())
    }

    /// Takes `channel` out of the window, leaving the rest of the set
    /// showing. The last channel out closes the window.
    pub fn stop_watch(&self, channel: &str) -> Result<(), String> {
        self.point_slot_at(channel, None)
            .then_some(())
            .ok_or_else(|| format!("{channel} is not being watched."))
    }

    /// Points one row of the window — a slot, or a channel on the Watch
    /// list — at `source`, replacing whatever it was showing, or empties
    /// it when `source` is `None`. Says whether that row was there at all.
    ///
    /// **One act, under one lock (R-35).** Re-pointing used to be a
    /// [`App::stop_watch`] followed by a start, which is two replacements
    /// for one operator action: the remaining set was spawned into a
    /// viewer of its own and then immediately killed to spawn the real
    /// one. Every extra spawn is another process joining the same
    /// multicast groups, and another chance for one of them to be left
    /// behind — which is what happened on shrimpbrat, where the previous
    /// viewer survived a re-patch and went on receiving all three streams
    /// at 79% of a core with nothing in the UI naming it.
    ///
    /// The stop is finished before the start begins: [`replace_watch`]
    /// reaps the old process on this thread, so two viewers are never
    /// joined to one group, even briefly.
    ///
    /// [`replace_watch`]: App::replace_watch
    fn point_slot_at(&self, label: &str, source: Option<watch::WatchSource>) -> bool {
        let mut slot = self.watch.lock().unwrap();
        // A finished session still counts as "this row is here": its row
        // is on the page saying what happened, and clearing it is a
        // reasonable thing to have asked for. It has no process to reap.
        let known = slot.as_ref().is_some_and(|handle| handle.watches(label));
        let showing: Vec<watch::WatchSource> = slot
            .as_ref()
            .filter(|handle| !handle.is_finished())
            .map(|handle| handle.sources())
            .unwrap_or_default();
        let live = showing.iter().any(|s| s.label() == label);
        if !live && source.is_none() {
            // Nothing to change. Emptying a row that is already empty must
            // not restart the window every *other* row is sharing.
            return known;
        }
        let mut sources: Vec<watch::WatchSource> =
            showing.into_iter().filter(|s| s.label() != label).collect();
        sources.extend(source);
        self.replace_watch(&mut slot, (!sources.is_empty()).then_some(sources));
        known || live
    }

    /// Stop whatever session is in `slot`, remember what its channels
    /// ended up saying, and start `channels` in its place.
    ///
    /// The old window is waited for rather than merely asked to go: two
    /// viewers joined to the same groups would briefly be the two-tap
    /// arrangement this whole design exists to avoid.
    fn replace_watch(
        &self,
        slot: &mut Option<Arc<WatchHandle>>,
        sources: Option<Vec<watch::WatchSource>>,
    ) {
        if let Some(old) = slot.take() {
            // Synchronous: the old viewer is dead, and has left its
            // multicast groups, before the new one below is started
            // (R-35). `stop_and_wait` kills on this thread rather than
            // asking the watch thread to get round to it.
            old.stop_and_wait();
            let mut finished = self.finished_watches.lock().unwrap();
            for row in old.snapshot() {
                finished.insert(row.channel.clone(), row);
            }
        }
        let Some(sources) = sources else {
            return;
        };
        // Whatever these streams did in an earlier session is no longer
        // what the UI should show for them.
        {
            let mut finished = self.finished_watches.lock().unwrap();
            for source in &sources {
                finished.remove(source.label());
            }
        }
        // The node's label is what a controller elsewhere calls this
        // machine, so it is what a window here introduces itself as (V-01).
        // Resolved BEFORE the settings lock below: interface_address() takes
        // that same lock, and taking it twice on one thread is a deadlock —
        // which is exactly how it shipped for ten minutes.
        let address = self
            .interface_address()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let (device, interface, results, identity) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.device.clone(),
                interface_of(&settings.config),
                settings.results.clone(),
                settings.config.node_label(&address),
            )
        };
        *slot = Some(watch::spawn(
            device,
            Arc::clone(&self.launcher),
            interface,
            Some(identity),
            results,
            self.receiving.clone(),
            sources,
        ));
    }

    /// Every channel with a watch session — live, or the last one that
    /// stopped, the same "stays visible until pressed again" rule the Test
    /// run panel follows.
    pub fn watch_states(&self) -> Vec<WatchState> {
        let live: Vec<WatchState> = self
            .watch
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.snapshot())
            .unwrap_or_default();
        let showing: Vec<&str> = live.iter().map(|row| row.channel.as_str()).collect();
        let stale: Vec<WatchState> = self
            .finished_watches
            .lock()
            .unwrap()
            .values()
            .filter(|row| !showing.contains(&row.channel.as_str()))
            .cloned()
            .collect();
        live.into_iter().chain(stale).collect()
    }

    /// Starts the Test Pattern Sender in row `row`.
    ///
    /// Refused while *that row* is already going — a row is one sender and
    /// one process, and starting a second generator into it would put two
    /// `lunalux-pattern`s on one group. Another row already sending is not
    /// a refusal: sending two patterns to two boxes at once is what this
    /// panel is for (G-02).
    ///
    /// It is still one machine, though, and the honest note belongs here
    /// rather than in a refusal: what a machine can sustain is measured
    /// per role (`goals/app-family.md`), and two 1080p60 senders on the
    /// fanless M2 is past what P-06 certified for one. The page says so;
    /// it does not decide for the operator.
    pub fn start_demo(&self, row: usize, request: DemoRequest) -> Result<(), String> {
        let row = self
            .sender_row(row)
            .ok_or_else(|| format!("This machine has no sender {}.", row + 1))?;
        // UI-05: a group the operator typed is refused when another sender
        // on this node already advertises it — two generators on one group
        // and port are one broken stream. The range's own groups are one
        // per row and cannot clash, so only a typed one is checked.
        if let Some(destination) = request.destination {
            let taken = crate::groups::advertised(&self.node);
            if let Some(other) = crate::groups::in_use(&taken, destination, &row.label) {
                return Err(format!(
                    "{destination} is already in use on this machine by {other}. Pick another \
                     group or port."
                ));
            }
        }
        let slot = self.demo_slot(&row.name);
        let mut current = slot.lock().unwrap();
        if current.as_ref().is_some_and(|demo| !demo.is_finished()) {
            return Err(format!("{} is already sending — stop it first.", row.name));
        }
        // Whatever was in this slot is finished, but "finished" is a phase
        // its thread wrote, not proof its process is gone: a generator that
        // was reported failed a moment ago may still be exiting. Reaping
        // the outgoing session before starting the new one costs nothing
        // when there is nothing left, and is the whole of R-35 when there
        // is.
        if let Some(previous) = current.take() {
            previous.reap();
        }
        let context = self.demo_context(row);
        // Whichever door started it, a restart puts it back (N-11).
        self.started.remember(&context.row.name, &request);
        *current = Some(demo::spawn(context, request));
        Ok(())
    }

    /// Everything a session of row `row` runs with, as the settings stand.
    fn demo_context(&self, row: crate::pattern_sender::Row) -> demo::DemoContext {
        let (device, interface, results, send_groups, interface_bindings, ptp) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.device.clone(),
                interface_of(&settings.config),
                settings.results.clone(),
                settings.config.send.groups.clone(),
                self.node.interface_names(),
                settings.config.ptp.enabled,
            )
        };
        demo::DemoContext {
            row,
            device,
            interface,
            interface_address: self.interface_address(),
            results,
            receiving: self.receiving.clone(),
            launcher: Arc::clone(&self.launcher),
            send_groups,
            arrival_budget: self.demo_arrival_budget,
            node: Arc::clone(&self.node),
            interface_bindings,
            ptp,
            ptp_lock_wait: *self.ptp_lock_wait.lock().unwrap(),
        }
    }

    /// The page's Start and Apply: starts row `row` with `request`,
    /// restarting it first when it is already sending, and — **routes
    /// first** (UI-07) — hands every receiver it feeds the new transport
    /// file *before* the new stream starts.
    ///
    /// **A description change is a new route** (MV-13's decision, UI-04's
    /// Apply). A receiver fits itself to the transport file it was patched
    /// with, so a live session never has its format changed in place: the
    /// row stops, every receiver routed to it is patched with the new file,
    /// and the row starts. Raster, rate, picture, sound on or off, Channel
    /// ID, shape, destination — anything that changes the file is the same
    /// operation, and an idle row's Start is too, because a receiver still
    /// holds whatever description it was last patched with.
    ///
    /// The order is the fix. UI-04 started the new stream first and
    /// patched after its arrival check: 15–20 s of a 720p stream decoded
    /// as 1080p on a converter (bench day 2026-09-27), and Stop + Start
    /// re-patched nothing at all, so a stereo description played a 16-ch
    /// stream. Now no receiver holds the old description while the new
    /// stream flows. The file comes from `lunalux-pattern --sdp-only`, and
    /// is checked against the real one once it exists.
    ///
    /// Returns the sentence the page shows.
    pub fn apply_demo(
        self: &Arc<Self>,
        row: usize,
        request: DemoRequest,
    ) -> Result<String, String> {
        let Some(this) = self.sender_row(row) else {
            return Err(format!("This machine has no sender {}.", row + 1));
        };
        let live = self.demo_sending_named(&this.name);
        // Asked before the stop, while the routing view still shows who is
        // listening. A route is found by what the receiver is listening
        // to, and the group does not change with the picture. An idle row
        // is still listened to: a receiver keeps its route when the sender
        // stops.
        let routes = routes_to_restore(&self.routing(), &this.label);
        let restarted = if live { "restarted" } else { "is starting" };
        if routes.is_empty() {
            if live {
                self.stop_demo_named(&this.name);
            }
            self.start_demo(row, request)?;
            return Ok(format!("{} {restarted} with these settings.", this.name));
        }
        // Described before the stop: `--sdp-only` sends nothing, and the
        // old stream keeps the picture up while it runs.
        let predicted = match demo::predict_sdp(&self.demo_context(this.clone()), &request) {
            Ok(sdp) => sdp,
            Err(problem) => return self.apply_patching_after(&this, request, routes, &problem),
        };
        let began = Instant::now();
        if live {
            self.stop_demo_named(&this.name);
        }
        let stopped = began.elapsed();
        let outcomes = self.repatch_all(&routes, &predicted);
        let patched = began.elapsed() - stopped;
        self.start_demo(row, request)?;
        let ok = outcomes.iter().filter(|o| o.is_ok()).count();
        if let Some(handle) = self.demo_handle_named(&this.name) {
            let took = if live {
                format!(
                    "{} to stop the old one, {} to patch",
                    millis(stopped),
                    millis(patched)
                )
            } else {
                format!("{} to patch", millis(patched))
            };
            handle.note(format!(
                "Routes first: {ok} of {} receiver{} patched with the new description before the \
                 stream started ({took}).",
                routes.len(),
                if routes.len() == 1 { "" } else { "s" },
            ));
            for (route, outcome) in routes.iter().zip(&outcomes) {
                handle.note(match outcome {
                    Ok(message) => message.clone(),
                    Err(problem) => format!("Could not patch {}: {problem}", route.receiver_name),
                });
            }
        }
        let app = Arc::clone(self);
        let name = this.name.clone();
        std::thread::Builder::new()
            .name("bench-apply-check".into())
            .spawn(move || app.confirm_description(&name, &predicted, &routes, began, live))
            .map_err(|e| format!("could not check the new stream: {e}"))?;
        Ok(format!(
            "{} {restarted}. Its {ok} receiver{} had the new description first.",
            this.name,
            if ok == 1 { "" } else { "s" }
        ))
    }

    /// UI-04's order, for when the new file cannot be had in advance:
    /// restart, then patch every route once the stream is up. Slower, and
    /// said so in the row's log, but never worse than not patching.
    fn apply_patching_after(
        self: &Arc<Self>,
        this: &crate::pattern_sender::Row,
        request: DemoRequest,
        routes: Vec<RouteBack>,
        problem: &str,
    ) -> Result<String, String> {
        if self.demo_sending_named(&this.name) {
            self.stop_demo_named(&this.name);
        }
        self.start_demo(this.index, request)?;
        if let Some(handle) = self.demo_handle_named(&this.name) {
            handle.note(format!(
                "The new description could not be had before starting ({problem}), so the \
                 receivers are patched once the stream is up instead."
            ));
        }
        let count = routes.len();
        let app = Arc::clone(self);
        let name = this.name.clone();
        std::thread::Builder::new()
            .name("bench-reroute".into())
            .spawn(move || app.restore_routes(&name, &routes))
            .map_err(|e| format!("could not put the routes back: {e}"))?;
        Ok(format!(
            "{} restarted. Patching {count} receiver{} again once it is sending.",
            this.name,
            if count == 1 { "" } else { "s" }
        ))
    }

    /// Every route handed `sdp`, all at once: each re-patch waits on its
    /// own device to settle, and the stream is off until the last one is
    /// through, so one after another would add their waits to the black.
    fn repatch_all(&self, routes: &[RouteBack], sdp: &str) -> Vec<Result<String, String>> {
        let connections = match self.connections() {
            Ok(connections) => connections,
            Err(problem) => return routes.iter().map(|_| Err(problem.clone())).collect(),
        };
        let local_media = self.local_media();
        std::thread::scope(|scope| {
            let running: Vec<_> = routes
                .iter()
                .map(|route| {
                    let connections = &connections;
                    let local_media = &local_media;
                    scope.spawn(move || {
                        connections.repatch(
                            &route.from_node,
                            &route.sender_id,
                            &route.to_node,
                            &route.receiver_id,
                            sdp,
                            local_media,
                        )
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|done| {
                    done.join()
                        .unwrap_or_else(|_| Err("the re-patch thread panicked".into()))
                })
                .collect()
        })
    }

    /// Once row `name`'s new stream has written its transport file, says
    /// how long the receivers were without a stream, and patches them
    /// again should the real file not be the one they were given — the
    /// clock locking in between is the case this exists for.
    fn confirm_description(
        &self,
        name: &str,
        predicted: &str,
        routes: &[RouteBack],
        began: Instant,
        was_live: bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let written = loop {
            let Some(handle) = self.demo_handle_named(name) else {
                return;
            };
            let state = handle.snapshot();
            if let Some(sdp) = state.sdp {
                break (handle, sdp);
            }
            if state.phase.is_finished() || Instant::now() >= deadline {
                handle.note("The new stream never started, so nothing is sending to the receivers patched for it.");
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let (handle, real) = written;
        handle.note(format!(
            "The new stream was on the wire {} after {}.",
            millis(began.elapsed()),
            if was_live {
                "the old one began to stop"
            } else {
                "Start"
            }
        ));
        if !demo::same_stream(predicted, &real) {
            handle.note(
                "Its description is not the one the receivers were given (the clock changed in \
                 between?), so they are patched again with the real one.",
            );
            self.restore_routes(name, routes);
        }
    }

    /// The session in row `name`'s slot, if there is one.
    fn demo_handle_named(&self, name: &str) -> Option<Arc<demo::DemoHandle>> {
        let slot = self.demos.lock().unwrap().get(name).cloned()?;
        let handle = slot.lock().unwrap().as_ref().map(Arc::clone);
        handle
    }

    /// Restarts on PTP every row that had to start free-running, once this
    /// machine's clock has locked (N-15).
    ///
    /// A stream declares its clock once, in the transport file it starts
    /// with, so a row that started before the lock says `localmac` for as
    /// long as it runs — which a converter on the house grandmaster reads
    /// as a clock it cannot follow. The only honest way onto PTP is a new
    /// stream with a new file, which is exactly Apply: the row restarts
    /// with **its own request** and every receiver it fed is patched again
    /// (UI-04), so each one sees the change of clock as the new route it
    /// is. Only a live row is judged, so a restart in progress is never
    /// restarted again.
    pub fn follow_host_clock(self: &Arc<Self>) {
        if !self.config().ptp.enabled || !demo::host_clock_locked() {
            return;
        }
        for row in self.sender_rows() {
            let Some(state) = self.demo_state_named(&row.name) else {
                continue;
            };
            let free_running = state
                .sdp
                .as_deref()
                .is_some_and(|sdp| !sdp.contains("a=ts-refclk:ptp="));
            if state.phase != demo::DemoPhase::Live || !free_running {
                continue;
            }
            lunalux_log::say!(
                "lunalux-bench: this machine's PTP clock has locked, so {} is restarting on it.",
                row.label
            );
            if let Err(problem) = self.apply_demo(row.index, state.request) {
                lunalux_log::say!(
                    "lunalux-bench: {} could not restart on PTP: {problem}",
                    row.label
                );
            }
        }
    }

    /// Waits for row `name`'s new session to be on the wire with its new
    /// transport file advertised, then patches each receiver in `routes`
    /// onto it again, saying what happened in that row's own log.
    fn restore_routes(&self, name: &str, routes: &[RouteBack]) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let handle = || {
            let slot = self.demos.lock().unwrap().get(name).cloned()?;
            let handle = slot.lock().unwrap().as_ref().map(Arc::clone);
            handle
        };
        loop {
            match handle().map(|h| h.snapshot().phase) {
                Some(demo::DemoPhase::Live) => break,
                Some(demo::DemoPhase::Starting) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                // Stopped, failed or never came up: there is nothing to
                // route to, and patching a receiver onto a stream that is
                // not there is the wedge this project learned to avoid.
                _ => {
                    if let Some(h) = handle() {
                        h.note("Not patching the receivers again: the new stream is not sending.");
                    }
                    return;
                }
            }
        }
        for route in routes {
            let follow_audio = self
                .connections()
                .is_ok_and(|c| c.route_carried_audio(&route.to_node, &route.receiver_id));
            let outcome = self.patch_connection(
                &route.from_node,
                &route.sender_id,
                &route.to_node,
                &route.receiver_id,
                follow_audio,
            );
            if let Some(h) = handle() {
                h.note(match outcome {
                    Ok(message) => format!("Patched again after the restart. {message}"),
                    Err(problem) => {
                        format!("Could not patch {} again: {problem}", route.receiver_name)
                    }
                });
            }
        }
    }

    /// Stops the Test Pattern Sender in row `row`, and does not return
    /// until its generator is gone from this machine.
    ///
    /// Synchronous because a restart must be safe (G-02): the next Start
    /// may land a moment after this returns, and two `lunalux-pattern`
    /// processes on one multicast group interleave their packets into one
    /// another's stream. [`DemoHandle::stop_and_wait`] lets the session's
    /// own thread do the orderly teardown first — the box's receiver is
    /// disconnected before the sender stops — and reaps whatever is left
    /// if that thread is wedged on a device that has gone away.
    ///
    /// The handle is cloned out from under the lock before any of that, so
    /// a row taking its three seconds to die never holds up the page.
    pub fn stop_demo(&self, row: usize) {
        let Some(row) = self.sender_row(row) else {
            return;
        };
        self.stop_demo_named(&row.name);
        // The operator's Stop is deliberate, so a restart leaves it off.
        self.started.forget(&row.name);
    }

    /// Starts again every row that was sending when this machine's last
    /// Bench stopped (N-11). Once per launch; the reconcile tick calls it.
    ///
    /// A row that will not start is marked not sending on the node, the
    /// way a controller's failed start is — a node advertising a sender
    /// nothing is feeding is the bench-day lie this exists to end. It stays
    /// in the list: nobody stopped it, and the next launch tries again.
    fn resume_started_rows(&self) {
        if self.resumed.swap(true, Ordering::SeqCst) {
            return;
        }
        let rows = self.sender_rows();
        for (name, page) in self.started.rows() {
            let Some(row) = rows.iter().find(|row| row.name == name) else {
                // Deleted from the settings file while Bench was not
                // running. The reshape would have forgotten it; so does this.
                self.started.forget(&name);
                continue;
            };
            if self.demo_sending_named(&row.name) {
                continue;
            }
            let started = DemoRequest::from_page(&page, row.index)
                .and_then(|request| self.start_demo(row.index, request));
            match started {
                Ok(()) => lunalux_log::say!(
                    "lunalux-bench: {} was sending when LunaLux last stopped, so it is sending again.",
                    row.label
                ),
                Err(problem) => {
                    self.node().sender_transmitting(&row.key, false);
                    lunalux_log::say!(
                        "lunalux-bench: {} was sending when LunaLux last stopped, and could not \
                         start again: {problem}",
                        row.label
                    );
                }
            }
        }
    }

    /// [`App::stop_demo`] for a row named rather than numbered — what a
    /// reshape uses to stop a generator whose row the operator has just
    /// deleted, and which therefore has no position left to name it by.
    fn stop_demo_named(&self, name: &str) {
        let handle = self
            .demos
            .lock()
            .unwrap()
            .get(name)
            .and_then(|slot| slot.lock().unwrap().as_ref().map(Arc::clone));
        if let Some(demo) = handle {
            demo.stop_and_wait();
        }
    }

    /// Whether row `row` is sending right now.
    pub fn demo_sending(&self, row: usize) -> bool {
        self.sender_row(row)
            .is_some_and(|row| self.demo_sending_named(&row.name))
    }

    fn demo_sending_named(&self, name: &str) -> bool {
        self.demos.lock().unwrap().get(name).is_some_and(|slot| {
            slot.lock()
                .unwrap()
                .as_ref()
                .is_some_and(|demo| !demo.is_finished())
        })
    }

    /// Whether any row is sending — what "the test pattern is sending"
    /// means now that there is more than one of them.
    ///
    /// Asked of every session on file rather than of the configured rows,
    /// because a generator belonging to a row the operator deleted a
    /// moment ago is still a `lunalux-pattern` putting packets on the
    /// wire, and anything that refuses to run while this machine is
    /// sending has to count it.
    pub fn any_demo_sending(&self) -> bool {
        let slots: Vec<_> = self.demos.lock().unwrap().values().cloned().collect();
        slots.iter().any(|slot| {
            slot.lock()
                .unwrap()
                .as_ref()
                .is_some_and(|demo| !demo.is_finished())
        })
    }

    /// The current or most recent session in row `row`.
    pub fn demo_state(&self, row: usize) -> Option<DemoState> {
        self.demo_state_named(&self.sender_row(row)?.name)
    }

    fn demo_state_named(&self, name: &str) -> Option<DemoState> {
        let slot = self.demos.lock().unwrap().get(name).cloned()?;
        let handle = slot.lock().unwrap().as_ref().map(Arc::clone);
        handle.map(|handle| handle.snapshot())
    }

    /// Every row this machine currently offers, in order, so the page can
    /// draw one card each. `None` is a row that has never been started —
    /// which the page shows as an empty sender rather than hiding, because
    /// it is a source a controller can already see.
    pub fn demo_states(&self) -> Vec<Option<DemoState>> {
        self.sender_rows()
            .iter()
            .map(|row| self.demo_state_named(&row.name))
            .collect()
    }

    /// The rows this machine offers right now, named and labelled (ADR
    /// 0024). Read from the settings every time rather than cached: the
    /// list is an operator setting, and the page has to follow a Save
    /// without a restart.
    pub fn sender_rows(&self) -> Vec<crate::pattern_sender::Row> {
        crate::pattern_sender::declared(&self.config(), &self.machine_label)
    }

    /// The row in position `index`, or `None` when this machine does not
    /// offer that many — which is what a request naming a row that has
    /// been deleted since the page last polled looks like.
    pub fn sender_row(&self, index: usize) -> Option<crate::pattern_sender::Row> {
        self.sender_rows().into_iter().nth(index)
    }

    /// The one lock behind row `name`'s generator, made on first use.
    fn demo_slot(&self, name: &str) -> DemoRow {
        Arc::clone(
            self.demos
                .lock()
                .unwrap()
                .entry(name.to_string())
                .or_default(),
        )
    }

    /// Applies new settings, writes them to the settings file, and says
    /// what happened in a sentence.
    ///
    /// Four rules, and each exists because the alternative is a mysterious
    /// failure later:
    ///
    /// - **Not while a test is running.** Changing the interface or the
    ///   device mid-run would leave a measurement of one machine filed as
    ///   evidence about another.
    /// - **A newly-requested blocking value refuses the save**, naming what
    ///   is wrong: a NIC that is not on this machine is a typo, and writing
    ///   it down only moves the failure somewhere less legible.
    /// - **An already-broken value the operator did not touch does not
    ///   refuse the rest of the save.** The page always resends the whole
    ///   form, so a config carried over from another Mac (a stale interface
    ///   name, say) would otherwise refuse every field on the page forever
    ///   — including the interface field itself, the one place there is to
    ///   fix it. Untouched-but-broken settings are left as they are, saved
    ///   or not, and named again in the result so the problem stays
    ///   visible rather than silently persisting.
    /// - **Everything else saves, and is said anyway.** A device that does
    ///   not answer may simply be switched off, and an operator setting a
    ///   bench up before plugging it in still needs somewhere to put its
    ///   address.
    pub fn save_settings(&self, requested: Config) -> Result<String, String> {
        if self
            .run
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|run| !run.is_finished())
        {
            return Err(
                "A test is running — stop it before changing settings, or the run would be \
                 measuring one machine and filed as evidence about another."
                    .to_string(),
            );
        }
        if self.any_demo_sending() {
            return Err(
                "A test pattern is sending — stop it before changing settings, or it would \
                 keep sending to a group or device this machine no longer agrees with."
                    .to_string(),
            );
        }

        let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
        let problems = requested.problems(&interfaces);
        let current = self.settings.lock().unwrap().config.clone();
        let mut refusals: Vec<&str> = Vec::new();
        let mut carried_over: Vec<&str> = Vec::new();
        for problem in problems.iter().filter(|p| p.blocking) {
            if setting_changed(&problem.setting, &requested, &current) {
                refusals.push(problem.message.as_str());
            } else {
                carried_over.push(problem.message.as_str());
            }
        }
        if !refusals.is_empty() {
            return Err(refusals.join(" "));
        }

        // Resolve an empty results directory before writing it down, so
        // the file records where evidence goes rather than an empty setting
        // every run would rediscover. A folder the file already names is
        // kept as it is: an installed Bench reads a development checkout's
        // folder as this machine's own (R-45), and writing that back would
        // move a development build's evidence too. What is created is the
        // folder this build will actually write to — never the checkout on
        // an installed one, which is what made macOS ask about the Desktop.
        let mut requested = requested;
        if requested.bench.results.as_os_str().is_empty() {
            requested.bench.results = requested.results_dir(None);
        }
        let effective = requested.results_dir(None);
        std::fs::create_dir_all(&effective)
            .map_err(|e| format!("Results cannot go in {}: {e}", effective.display()))?;
        requested
            .write(&self.config_path)
            .map_err(|e| e.to_string())?;

        let port_changed = {
            let mut settings = self.settings.lock().unwrap();
            let changed = settings.config.bench.port != requested.bench.port;
            *settings = Settings::from_config(requested.clone());
            changed
        };
        // The slots are the one part of this machine's advertised identity
        // an operator reshapes without restarting (M6-08): the node's own
        // name and address are frozen for the session, but its receivers
        // are resources on it, and `ver_rcv` is how a reshape is announced.
        self.reshape_slots(&requested);
        // The clock follows the save, like the slots do and unlike the
        // node's own identity: turning PTP on is meant to take effect now
        // (ADR 0030 §2), and applying settings that did not change leaves
        // the running follower exactly where it was.
        let ptp = self.apply_ptp_settings(&requested);
        self.refresh_status();

        let mut message = format!("Saved to {}.", self.config_path.display());
        // A clock that was asked for and did not start is the operator's
        // business right now, not something to find later in a log.
        if ptp.enabled && !ptp.running {
            if let Some(note) = &ptp.note {
                message.push(' ');
                message.push_str(note);
            }
        }
        if let Some(said) = settings::reachability(requested.device.endpoint().as_deref()) {
            message.push(' ');
            message.push_str(&said);
        }
        if port_changed {
            message.push_str(&format!(
                " The page's port is now {}, which takes effect the next time LunaLux Bench \
                 starts.",
                requested.bench.port
            ));
        }
        for said in carried_over.into_iter().chain(
            problems
                .iter()
                .filter(|p| !p.blocking)
                .map(|p| p.message.as_str()),
        ) {
            message.push(' ');
            message.push_str(said);
        }
        Ok(message)
    }

    /// Turns this launch's run log on or off (L-01), and writes the
    /// choice into the settings file.
    ///
    /// Deliberately *not* routed through [`App::save_settings`]: that
    /// refuses while a test is running, because saving changes what this
    /// machine is and a run filed against changed settings is evidence
    /// about neither machine. This changes nothing about the machine — and
    /// the run an operator most wants logged is the one that is already
    /// going wrong, which is precisely the run `save_settings` would
    /// refuse to touch.
    ///
    /// The file write is best-effort and separate from the switch: logging
    /// starting is what the operator asked for, and a settings file that
    /// could not be written is worth a sentence but not worth refusing
    /// them.
    pub fn set_logging(&self, on: bool) -> Result<String, String> {
        let config = self.config();
        let mut message = crate::runlog::set(on, &config, &self.config_path)?;
        let persisted = {
            let mut settings = self.settings.lock().unwrap();
            if settings.config.bench.logging == on {
                None
            } else {
                settings.config.bench.logging = on;
                Some(settings.config.clone())
            }
        };
        if let Some(config) = persisted {
            if let Err(e) = config.write(&self.config_path) {
                message.push_str(&format!(
                    " (The switch is set, but {} could not be updated: {e} — it will be off again                      next time LunaLux Bench starts.)",
                    self.config_path.display()
                ));
            }
        }
        Ok(message)
    }

    fn interface_address(&self) -> Option<Ipv4Addr> {
        find_interface(&self.interface())
            .ok()
            .flatten()
            .and_then(|i| i.primary_ipv4())
    }
}

/// The sentence for [`App::stale_address_note`], split out from the App so
/// the wording can be tested without standing a whole bench up.
///
/// `was` is the address the node was built with, `now` what
/// [`crate::node::host`] answers for the same settings today, and
/// `interface` the NMOS link's kernel name (empty when none is set).
/// `localhost` is `host`'s own word for "no link, or none with an
/// address", on either side.
fn stale_address_note(was: &str, now: &str, interface: &str) -> Option<String> {
    // Nothing changed: still `None` when a node that has stayed on
    // localhost throughout was never advertised, so there is nothing out
    // there holding a stale address to correct.
    if now == was {
        return None;
    }
    // R-33: the node never coming up at all (`was == "localhost"`, its own
    // never-resolved fallback) and the settings as saved now resolving one
    // is its own case, with its own short sentence — see
    // [`nmos_would_start_now`].
    if nmos_would_start_now(was, now) {
        return Some(restart_to_start_note(interface));
    }
    let interface = if interface.is_empty() {
        "the NMOS link"
    } else {
        interface
    };
    Some(match (was, now) {
        // The interface is gone, or is back without an address — the
        // unplugged-adapter case itself.
        (_, "localhost") => format!(
            "This machine is telling the network it is at {was}, but {interface} has no address \
             now. Anything routed here will not arrive until {interface} is back and LunaLux \
             Bench has been restarted."
        ),
        (_, has) => format!(
            "This machine is telling the network it is at {was}, but {interface} is now at {has}. \
             Restart LunaLux Bench so its node moves with it — until then a controller is being \
             handed an address that is no longer here."
        ),
    })
}

/// Whether this machine's node did not come up at startup, and the
/// settings as saved would let it start now (R-33).
///
/// `crate::node::host` only ever answers `localhost` when its NMOS link
/// could not be resolved at all — a real loopback link prints its address,
/// `127.0.0.1`, not this word — so `was == "localhost"` is exactly "the
/// node did not come up" and `now != "localhost"` is exactly
/// "`nmos_link(config)` resolves against the settings as saved". That is
/// the one comparison ADR 0018's silent dead end asks for, and it is
/// already what `was`/`now` carry into [`stale_address_note`] — this names
/// it so [`App::nmos_restart_note`] and [`App::discovered`] can ask the
/// same question without a second way to compute either half of it.
fn nmos_would_start_now(was: &str, now: &str) -> bool {
    was == "localhost" && now != "localhost"
}

/// R-33's one sentence, quoted from the brief: three call sites
/// (Connections' `self_note`, Settings, and `/api/status`'s `nodes`
/// section) say this and nothing else about it, so an operator reads the
/// same words wherever they are looking.
fn restart_to_start_note(interface: &str) -> String {
    let interface = if interface.is_empty() {
        "the NMOS link"
    } else {
        interface
    };
    format!(
        "Settings changed since launch. Quit and reopen LunaLux Bench to start the node on \
         {interface}."
    )
}

/// Which network NMOS discovery runs on and which one carries video, as
/// one sentence for the Connections panel — or `None` when there is
/// nothing to say.
///
/// ADR 0020 §5: under out-of-band control, a node being found on a network
/// other than the media one is the *normal* case, and must never read as
/// a warning — that would nag every correctly built facility. So this is
/// display, not diagnosis: `None` when either interface is unset (the
/// no-NMOS-link and kernel-routes-media states already say their own
/// piece elsewhere) or when the two names are the same, which is every
/// single-NIC bench and needs no sentence at all. Otherwise a plain
/// statement of both names — it never compares whether the two can reach
/// each other, and it never suggests changing either. R-26's whole
/// finding was that the silence was the bug, not the divergence.
/// Whether the named media interface can receive multicast right now, as
/// [`App::local_media`] answers it from a live interface list.
///
/// Checked on the same terms `Config::problems` checks it with in
/// Settings — named, up, running, addressed, multicast-capable — because
/// a patch that would fail for a reason Settings would already have said
/// out loud deserves the same sentence, not a second, differently-worded
/// one invented here.
fn local_media(name: Option<&str>, interfaces: &[lunalux_net::Interface]) -> LocalMedia {
    let unusable = |reason: String| LocalMedia {
        usable: false,
        reason: Some(reason),
    };
    let Some(name) = name else {
        return unusable("no media interface is chosen in Settings".to_string());
    };
    let Some(interface) = interfaces.iter().find(|i| i.name == name) else {
        return unusable(format!(
            "there is no interface called {name} on this machine"
        ));
    };
    if !interface.flags.is_up || !interface.flags.is_running {
        return unusable(format!("{name} is not up and connected"));
    }
    if interface.primary_ipv4().is_none() {
        return unusable(format!("{name} has no IPv4 address"));
    }
    if !interface.flags.supports_multicast {
        return unusable(format!("{name} cannot carry multicast"));
    }
    LocalMedia {
        usable: true,
        reason: None,
    }
}

fn network_split_note(nmos: Option<&str>, media: Option<&str>) -> Option<String> {
    let nmos = nmos?;
    let media = media?;
    if nmos == media {
        return None;
    }
    Some(format!(
        "NMOS discovery and control run on {nmos}. Video runs on {media}. \
         That is deliberate, not a fault — change it in Settings. \
         A node found here may carry video on a network this machine cannot see."
    ))
}

/// The configured interface's kernel name, or `""` — the spelling the
/// status panel and the socket code have always taken.
fn interface_of(config: &Config) -> String {
    config.interface(None).unwrap_or_default()
}

/// A stream description the operator already has in hand, as something a
/// window can be pointed at — refusing un-parseable text now, with the
/// paste panel's own vocabulary, rather than letting a viewer window open
/// and die.
///
/// Free rather than a method, and separate from the act of showing it, so
/// that every door into a slot can check the description *before* it stops
/// whatever that slot was already showing (R-35): a controller sending
/// nonsense must not be able to blank a working picture on its way to
/// being refused.
fn pasted_source(name: Option<&str>, sdp: &str) -> Result<watch::WatchSource, String> {
    let understood = crate::sdp_paste::understand("The pasted SDP", sdp)?;
    let name = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            understood
                .session_name
                .clone()
                .unwrap_or_else(|| "Pasted stream".to_string())
        });
    Ok(watch::WatchSource::Pasted {
        name,
        sdp: sdp.to_string(),
    })
}

/// The rules a Save applies to `[viewer] slots`, applied to a list built
/// here rather than typed — and one more that only a built list can break:
/// a name with a comma in it would come back from the settings file as two
/// slots.
fn check_slot_list(slots: &[String]) -> Result<(), String> {
    let parsed = lunalux_config::parse_slot_list(&slots.join(", "))?;
    if parsed != slots {
        return Err("A viewer's name cannot contain a comma.".to_string());
    }
    Ok(())
}

/// A path or a name, quoted, for use in a refusal — so a message reads
/// `"Camera 1" does not read as an SDP file` rather than running the name
/// into the sentence around it.
fn quoted(what: &str) -> String {
    format!("\"{what}\"")
}

/// Where the values LunaLux is working from came from.
///
/// R-03: *"the bench should state plainly whether it is working from
/// manual settings or (later) a registry, so an operator is never guessing
/// which source a value came from."* There is exactly one answer today,
/// and that is precisely why it has to be said — an operator who cannot
/// see the answer will assume the one that suits them, and half the time
/// that will be the registry that is not there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    /// The registry this machine's settings name, if any.
    ///
    /// Stored since R-01 and, since N-04, **actually consulted**: it is
    /// the manual half of ADR 0021's find-a-registry, and it is
    /// authoritative when set. What it is not is proof that the registry
    /// answered — that is [`Mode::registration`], and the difference
    /// between the two is the whole reason a wrong address must fail with
    /// a name rather than silently.
    pub registry_configured: Option<String>,
    /// What this machine's registration is actually doing (N-04).
    pub registration: RegistrationStatus,
    /// How many streams have been saved by hand.
    pub saved_streams: usize,
}

impl Mode {
    /// The short word for the mode, for a badge.
    ///
    /// Registered is a genuinely different mode and not a decoration on
    /// the manual one: when a registry holds this machine, a controller
    /// finds it without browsing and without anybody typing its address.
    /// Being on the way to a registry is still Manual, because until the
    /// registry has us nothing about where these values came from has
    /// changed.
    pub fn name(&self) -> &'static str {
        match self.registration.state {
            RegistrationState::Registered => "Registered",
            _ => "Manual",
        }
    }

    /// The sentence under the badge: what that means, and what would
    /// change it.
    pub fn explanation(&self) -> String {
        let mut said = String::from(
            "Every address on this page comes from this machine's settings file and the streams \
             you have pasted in — nothing is discovered.",
        );
        // What the registry is doing is a fact about this machine, not a
        // promise about the page, so it is said as its own sentence rather
        // than folded into the one above. Before N-04 this slot said the
        // registry setting was never consulted by anything; it is now, and
        // a label that kept saying otherwise would be the one thing an
        // operator cannot check for themselves.
        said.push(' ');
        said.push_str(&self.registration.line());
        if let (Some(endpoint), RegistrationState::NoRegistry) =
            (&self.registry_configured, self.registration.state)
        {
            // Written down and not joined: either nothing has tried yet
            // (no NMOS link) or it is not answering. Saying the address
            // back is what lets an operator spot a typo in it.
            said.push_str(&format!(
                " A registry is written down ({endpoint}) and this machine is not on it."
            ));
        }
        if let Some(fault) = &self.registration.fault {
            said.push(' ');
            said.push_str(fault);
        }
        if self.saved_streams > 0 {
            said.push_str(&format!(
                " {} stream{} saved on this machine.",
                self.saved_streams,
                if self.saved_streams == 1 {
                    " is"
                } else {
                    "s are"
                }
            ));
        }
        said
    }
}

/// A duration as a row's log says it: milliseconds under a second, else
/// seconds to a tenth.
fn millis(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{} ms", d.as_millis())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

/// One receiver a restarted row patches again (UI-04).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteBack {
    from_node: String,
    sender_id: String,
    to_node: String,
    receiver_id: String,
    /// What to call the receiver in the row's log.
    receiver_name: String,
}

/// Every receiver on the network listening to this machine's source
/// labelled `label`, as the routing view sees it now.
///
/// Video receivers are enough where the destination also has audio: the
/// patch follows the sound to its audio receiver itself (NMOS-FIX-01), so
/// patching that one too would be the same PATCH twice. An audio receiver
/// routed on its own, with nothing of the same node's video on this
/// source, is patched in its own right.
fn routes_to_restore(routing: &Routing, label: &str) -> Vec<RouteBack> {
    let Some(this) = routing.nodes.iter().find(|node| node.is_self) else {
        return Vec::new();
    };
    let ids: Vec<&str> = this
        .devices
        .iter()
        .flat_map(|device| &device.sources)
        .filter(|source| source.name == label)
        .map(|source| source.id.as_str())
        .collect();
    let mut routes = Vec::new();
    for node in &routing.nodes {
        let listening: Vec<_> = node
            .devices
            .iter()
            .flat_map(|device| &device.destinations)
            .filter(|destination| {
                destination.source_node.as_deref() == Some(this.key.as_str())
                    && destination
                        .source_id
                        .as_deref()
                        .is_some_and(|id| ids.contains(&id))
            })
            .collect();
        let has_video = listening.iter().any(|d| d.essence != "audio");
        for destination in listening {
            if has_video && destination.essence == "audio" {
                continue;
            }
            routes.push(RouteBack {
                from_node: this.key.clone(),
                sender_id: destination.source_id.clone().unwrap_or_default(),
                to_node: node.key.clone(),
                receiver_id: destination.id.clone(),
                receiver_name: format!("{} on {}", destination.name, node.label),
            });
        }
    }
    routes
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- UI-04: a raster change is a new route --------------------------

    fn source(id: &str, name: &str) -> crate::connections::SourceView {
        crate::connections::SourceView {
            id: id.into(),
            name: name.into(),
            also_called: None,
            essence: "video".into(),
            format: None,
            destination: None,
            note: None,
            media_type: None,
            sending: Some(true),
        }
    }

    fn destination(
        id: &str,
        name: &str,
        essence: &str,
        from: Option<(&str, &str)>,
    ) -> crate::connections::DestinationView {
        crate::connections::DestinationView {
            id: id.into(),
            name: name.into(),
            also_called: None,
            essence: essence.into(),
            receiving: from.is_some(),
            listening_to: None,
            source: None,
            source_node: from.map(|(node, _)| node.to_string()),
            source_id: from.map(|(_, id)| id.to_string()),
            note: None,
            media_types: Vec::new(),
            signal: None,
            signal_by: None,
        }
    }

    fn node(
        key: &str,
        is_self: bool,
        sources: Vec<crate::connections::SourceView>,
        destinations: Vec<crate::connections::DestinationView>,
    ) -> crate::connections::NodeView {
        crate::connections::NodeView {
            key: key.into(),
            label: key.into(),
            endpoint: String::new(),
            is_self,
            reachable: true,
            can_be_routed: true,
            note: None,
            detail: None,
            devices: vec![crate::connections::DeviceView {
                id: format!("{key}-device"),
                name: key.into(),
                sources,
                destinations,
            }],
        }
    }

    /// Every receiver listening to the restarted row comes back, on any
    /// node, and nothing listening to anything else does. A converter's
    /// audio receiver is left to the video patch, which follows the sound
    /// itself; an audio receiver routed on its own is patched in its own
    /// right.
    #[test]
    fn a_restarted_row_puts_back_every_route_to_it_and_no_other() {
        let routing = Routing {
            nodes: vec![
                node(
                    "me",
                    true,
                    vec![source("s1", "Mac.Bars"), source("s2", "Mac.Grid")],
                    vec![],
                ),
                node(
                    "box",
                    false,
                    vec![],
                    vec![
                        destination("v1", "SDI 1", "video", Some(("me", "s1"))),
                        destination("a1", "SDI 1/Audio", "audio", Some(("me", "s1"))),
                        destination("v2", "SDI 2", "video", Some(("me", "s2"))),
                        destination("v3", "SDI 3", "video", None),
                    ],
                ),
                node(
                    "wall",
                    false,
                    vec![],
                    vec![destination("t1", "Tile 1", "video", Some(("me", "s1")))],
                ),
                node(
                    "desk",
                    false,
                    vec![],
                    vec![destination("m1", "Monitor", "audio", Some(("me", "s1")))],
                ),
            ],
            ..Routing::default()
        };
        let routes = routes_to_restore(&routing, "Mac.Bars");
        let got: Vec<(&str, &str)> = routes
            .iter()
            .map(|r| (r.to_node.as_str(), r.receiver_id.as_str()))
            .collect();
        assert_eq!(got, [("box", "v1"), ("wall", "t1"), ("desk", "m1")]);
        assert!(routes
            .iter()
            .all(|r| r.from_node == "me" && r.sender_id == "s1"));
        assert!(routes_to_restore(&routing, "Mac.Nothing").is_empty());
    }

    /// R-24's third finding, the half about *this* machine. A media NIC
    /// that comes back on a different DHCP lease leaves the node
    /// publishing `href` and `manifest_href` for an address that is not
    /// here any more — and `interfaces/configuration.md` ratifies that
    /// the node keeps the identity it started with, so the honest thing
    /// (short of the architect changing that contract) is to say so and
    /// name the one action that fixes it.
    #[test]
    fn a_media_nic_that_came_back_on_another_address_is_said_rather_than_left_silent() {
        let note = stale_address_note("10.0.0.100", "10.0.0.117", "en5")
            .expect("this machine is advertising an address it no longer has");
        assert!(note.contains("10.0.0.100"), "the stale address: {note}");
        assert!(note.contains("10.0.0.117"), "the real one: {note}");
        assert!(note.contains("en5"), "which interface moved: {note}");
        assert!(note.contains("Restart"), "what to do about it: {note}");
    }

    /// The unplug itself, before any replug: `node::host` answers
    /// `localhost` for an interface that is gone or has no address, and
    /// that is not "this machine moved to loopback" — it is "there is
    /// nowhere for anything routed here to arrive".
    #[test]
    fn an_interface_that_has_gone_says_nothing_can_arrive_rather_than_naming_loopback() {
        let note = stale_address_note("10.0.0.100", "localhost", "en5")
            .expect("the interface this node was addressed from is gone");
        assert!(!note.contains("localhost"), "a person reads this: {note}");
        assert!(note.contains("no address now"), "{note}");
        assert!(note.contains("en5"), "{note}");
    }

    #[test]
    fn an_address_that_still_holds_is_not_worth_a_sentence() {
        assert_eq!(stale_address_note("10.0.0.100", "10.0.0.100", "en5"), None);
    }

    /// A node that started *and stayed* on loopback was never advertised
    /// (`advertise::is_reachable_from_the_network`), so nothing on the
    /// network is holding a stale address for it.
    #[test]
    fn a_node_that_stayed_on_loopback_has_no_stale_address_to_correct() {
        assert_eq!(stale_address_note("localhost", "localhost", ""), None);
    }

    /// R-28/R-33: the sibling case the guard above used to swallow.
    /// `bridge0` had no address when Bench started, so the node came up on
    /// `localhost` — genuinely never advertised, same as the case above —
    /// but the interface has since gained an address, so the node would
    /// start if only it were relaunched. R-33 gave this its own short,
    /// named-action sentence (`nmos_would_start_now`) rather than the
    /// longer "why" R-28 shipped it with — the test below this one pins
    /// the exact wording.
    #[test]
    fn an_interface_that_gained_an_address_after_starting_on_loopback_says_restart() {
        let note = stale_address_note("localhost", "10.0.0.100", "en5")
            .expect("an address became available and nobody was told to restart for it");
        assert!(note.contains("en5"), "which interface: {note}");
        assert!(
            note.to_lowercase().contains("quit and reopen"),
            "the one action, named: {note}"
        );
    }

    /// R-33's acceptance criterion at the sentence level: the exact words
    /// the brief asks for, with the interface named and nothing else piled
    /// on — "short sentences" per R-28's own review note on this class of
    /// message.
    #[test]
    fn r33_the_exact_sentence_names_the_action_and_nothing_else() {
        assert_eq!(
            stale_address_note("localhost", "10.0.0.100", "en12").as_deref(),
            Some(
                "Settings changed since launch. Quit and reopen LunaLux Bench to start the node \
                 on en12."
            )
        );
    }

    /// With no NMOS link named at all — `nmos_link`'s "no NMOS link is
    /// chosen" case — the sentence still reads as English rather than
    /// naming an empty string.
    #[test]
    fn r33_with_no_interface_named_the_sentence_says_the_nmos_link() {
        let note = stale_address_note("localhost", "10.0.0.100", "")
            .expect("localhost to a real address is always worth a sentence");
        assert!(note.contains("the NMOS link"), "{note}");
    }

    /// The distinction the brief draws between "would start now" and
    /// "started, then moved" — both pass through `stale_address_note`, and
    /// only the first is R-33's case. A node that started on a real
    /// address and later lost it (`was` a real address, `now`
    /// `"localhost"`) is the R-24 unplugged-adapter shape, not this one.
    #[test]
    fn r33_would_start_now_is_only_the_never_came_up_shape() {
        assert!(!nmos_would_start_now("10.0.0.100", "localhost"));
        assert!(!nmos_would_start_now("10.0.0.100", "10.0.0.117"));
        assert!(!nmos_would_start_now("localhost", "localhost"));
        assert!(nmos_would_start_now("localhost", "10.0.0.100"));
    }

    /// With no interface configured there is no kernel name to name, and
    /// the sentence must still read as English. It names the NMOS link
    /// rather than the media interface (R-30): the address a node is
    /// telling the network about is the one it binds and advertises, and
    /// since ADR 0020 that is the control interface's.
    #[test]
    fn with_no_interface_configured_the_sentence_still_names_something() {
        let note = stale_address_note("10.0.0.100", "localhost", "")
            .expect("the address it started with is gone either way");
        assert!(note.contains("the NMOS link"), "{note}");
    }

    /// ADR 0020 §5: two Macs discovering each other over Wi-Fi while a
    /// Thunderbolt bridge carried the video is the *normal* out-of-band
    /// shape, and the panel has to say which network is which.
    #[test]
    fn nmos_and_media_on_different_interfaces_are_named_for_the_operator() {
        let note = network_split_note(Some("en0"), Some("en5"))
            .expect("an operator set these apart deliberately");
        assert!(note.contains("en0"), "the NMOS link: {note}");
        assert!(note.contains("en5"), "the media interface: {note}");
        assert!(
            !note.to_lowercase().contains("warn")
                && !note.to_lowercase().contains("wrong")
                && !note.to_lowercase().contains("fix"),
            "divergence is displayed, never flagged as a fault (ADR 0020 §8): {note}"
        );
    }

    /// The single-NIC case — every LunaLux bench today — earns no sentence
    /// at all. Saying "NMOS and video are both on en5" on every correctly
    /// built plant is exactly the nag ADR 0020 rules out.
    #[test]
    fn the_same_interface_for_both_roles_is_not_worth_a_sentence() {
        assert_eq!(network_split_note(Some("en5"), Some("en5")), None);
    }

    /// Neither interface named yet — a fresh install, or a machine with no
    /// NMOS link chosen — already gets its own message elsewhere
    /// ([`crate::node::nmos_link`]); this must not pile on a second one.
    #[test]
    fn with_nothing_configured_there_is_nothing_to_split() {
        assert_eq!(network_split_note(None, None), None);
        assert_eq!(network_split_note(None, Some("en5")), None);
        assert_eq!(network_split_note(Some("en0"), None), None);
    }

    fn iface(name: &str, ipv4: &[Ipv4Addr], up: bool, multicast: bool) -> lunalux_net::Interface {
        lunalux_net::Interface {
            name: name.to_string(),
            index: 1,
            ipv4: ipv4.to_vec(),
            netmask: Vec::new(),
            flags: lunalux_net::InterfaceFlags {
                is_up: up,
                is_running: up,
                is_loopback: false,
                supports_multicast: multicast,
            },
            mtu: Some(1500),
            mac: None,
        }
    }

    /// The pre-patch check R-26 asks for, on the same terms
    /// `Config::problems` already checks a media interface with — a
    /// working one is `usable` and names nothing.
    #[test]
    fn a_working_media_interface_is_usable() {
        let interfaces = vec![iface("en5", &[Ipv4Addr::new(10, 0, 0, 5)], true, true)];
        assert_eq!(
            local_media(Some("en5"), &interfaces),
            LocalMedia {
                usable: true,
                reason: None
            }
        );
    }

    #[test]
    fn no_media_interface_chosen_is_unusable_and_says_so() {
        let media = local_media(None, &[]);
        assert!(!media.usable);
        assert!(media.reason.unwrap().contains("no media interface"));
    }

    #[test]
    fn a_vanished_media_interface_is_unusable_and_names_itself() {
        let media = local_media(Some("en5"), &[]);
        assert!(!media.usable);
        assert!(media.reason.unwrap().contains("en5"));
    }

    #[test]
    fn an_interface_with_nothing_plugged_in_is_unusable() {
        let interfaces = vec![iface("en5", &[], false, true)];
        let media = local_media(Some("en5"), &interfaces);
        assert!(!media.usable);
        assert!(media.reason.unwrap().contains("en5"));
    }

    #[test]
    fn an_interface_that_cannot_carry_multicast_is_unusable() {
        let interfaces = vec![iface("lo0", &[Ipv4Addr::LOCALHOST], true, false)];
        let media = local_media(Some("lo0"), &interfaces);
        assert!(!media.usable);
        assert!(media.reason.unwrap().contains("multicast"));
    }
}
