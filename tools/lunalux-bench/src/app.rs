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
use lunalux_node_service::{GroupCheck, GroupSuggestion, Service};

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
    /// What a standalone Watch window says it is receiving, by channel
    /// label (N-14): `viewer-dev --sdp` already knows what to show, and
    /// only reports what arrived, which these turn into the report the
    /// utilization page reads.
    watch_meters: Mutex<HashMap<String, lunalux_node_service::Meter>>,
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
    /// What each row is set to, kept through its Stop and across a restart
    /// (P-10), so its card and a controller's start show the row's own
    /// picture rather than the defaults.
    row_settings: StartedRows,
    /// Each row's own group (N-29, ADR 0037), written by the node's build
    /// before this was opened.
    row_groups: crate::row_groups::RowGroups,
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
    /// The senders whose routes a pattern row's Apply is moving itself, by
    /// node key (N-31): [`crate::follow`] leaves them alone meanwhile.
    held: Arc<crate::follow::Held>,
    /// When this engine started (N-29): discovery needs a while to find
    /// the rest of the network, and a group checked before then is not
    /// checked.
    born: Instant,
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
    /// Every other LunaLux engine on the network, and this machine's own
    /// walls and Viewer (N-12). Started with NMOS, like discovery.
    machines: Mutex<Option<Arc<crate::network::Machines>>>,
    /// The name this machine goes by on the network, fixed at startup for
    /// the same reason the node's own label is (`interfaces/
    /// configuration.md`): a node that renames itself mid-session is a
    /// different node to everything watching it.
    ///
    /// Every sender row's advertised label is built from this, so it is
    /// settled once here rather than recomputed per row against settings
    /// that may have been saved since (ADR 0024).
    ///
    /// Set once more, at most, by [`App::address_node`] (LX-18): a node
    /// built while its link had no address takes its name again when the
    /// address comes — the same host name, unless the machine has none
    /// and is called by its address (N-28).
    machine_label: Mutex<String>,
    /// The address this machine's node was built with — what a controller
    /// reads back in `href` and `manifest_href`.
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
    ///
    /// LX-18's one exception: a node still on `localhost` because its link
    /// had no address yet takes the link's first address when it comes
    /// ([`App::address_node`]), before it is served.
    node_address: Mutex<String>,
    /// The interface this engine is waiting on before its node, PTP and
    /// network listeners can start (LX-18): named in the settings, and not
    /// on this machine or without an IPv4 address yet. `None` once they
    /// have started, and on an engine that never had to wait.
    waiting_for: Mutex<Option<String>>,
    /// What [`crate::startup::bring_up_network`] brought up, held for the
    /// life of the process: dropping its advertisements withdraws them.
    network: Mutex<Option<crate::startup::Nmos>>,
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

/// What an engine has on air (R-43): see [`App::on_air`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnAir {
    /// The pattern rows sending, by name.
    pub sending: Vec<String>,
    /// The Watch channels this engine's own viewer window is showing, by
    /// name — it closes with the engine (P-03). LunaLux Viewer's windows
    /// are an application of their own and are not counted (V-06).
    pub receiving: Vec<String>,
}

impl OnAir {
    /// Whether quitting would take anything off the air.
    pub fn is_empty(&self) -> bool {
        self.sending.is_empty() && self.receiving.is_empty()
    }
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
        "send.last_group" => requested.send.groups.last_group != current.send.groups.last_group,
        "send.reserved" => requested.send.reserved != current.send.reserved,
        "send.port" => requested.send.groups.port != current.send.groups.port,
        "send.ttl" => requested.send.ttl != current.send.ttl,
        "receive.first_group" => {
            requested.receive.groups.first_group != current.receive.groups.first_group
        }
        "receive.last_group" => {
            requested.receive.groups.last_group != current.receive.groups.last_group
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
        let row_settings = StartedRows::settings_beside(&config_path);
        let row_groups = crate::row_groups::RowGroups::beside(&config_path);
        let app = Arc::new(Self {
            node,
            node_service,
            machine_label: Mutex::new(machine_label),
            node_address: Mutex::new(node_address),
            waiting_for: Mutex::new(None),
            network: Mutex::new(None),
            hosted_registry: Mutex::new(None),
            discovery: Mutex::new(None),
            registrar: Mutex::new(None),
            connections: Mutex::new(None),
            machines: Mutex::new(None),
            settings: Mutex::new(settings),
            config_path,
            status: Mutex::new(status),
            run: Mutex::new(None),
            receiving: Receiving::new(),
            watch: Mutex::new(None),
            finished_watches: Mutex::new(HashMap::new()),
            watch_meters: Mutex::new(HashMap::new()),
            demos: Mutex::new(HashMap::new()),
            started,
            row_settings,
            row_groups,
            resumed: AtomicBool::new(false),
            launcher,
            demo_arrival_budget,
            loopback_arrival_budget,
            ptp_lock_wait: Mutex::new(demo::PTP_LOCK_WAIT),
            held: Arc::default(),
            born: Instant::now(),
        });
        // ADR 0035 decision 4: every receiver registered on this machine's
        // node advertises the same cap, read fresh (never cached here) so
        // a link's MTU changing needs nothing further from this app. Weak,
        // like `spawn_discovery`'s callback: the service must not keep the
        // app alive.
        let weak = Arc::downgrade(&app);
        app.node_service.set_max_udp_provider(move || {
            weak.upgrade().and_then(|app| app.media_interface_mtu_cap())
        });
        // N-29 (ADR 0037): an app on this machine — the OBS output, a wall,
        // a pattern from a terminal — asks here for a new sender's group
        // and for who has one. Weak, for the same reason.
        app.node_service
            .answer_groups(EngineGroups(Arc::downgrade(&app)));
        app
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

    /// This machine's media interface's own link MTU, or `None` when no
    /// interface is configured or its MTU cannot be read (TR-08: "the
    /// engine reads its media interface's MTU"). Read fresh every call —
    /// never cached — so a link change is reflected on the very next
    /// `/api/v1/engine` request or receiver registration, with nothing
    /// here polling for it.
    pub(crate) fn media_interface_mtu(&self) -> Option<u32> {
        let name = self.interface();
        if name.is_empty() {
            return None;
        }
        lunalux_net::list_interfaces()
            .ok()?
            .into_iter()
            .find(|i| i.name == name)?
            .mtu
    }

    /// Why this machine cannot send large packets, when it cannot (ADR
    /// 0035 decision 6): its media interface is below a jumbo MTU. `None`
    /// when it can — or when its MTU cannot be read, which is not refused:
    /// `lunalux-pattern` checks the datagram against the interface itself.
    pub(crate) fn large_packets_unavailable(&self) -> Option<String> {
        large_packets_unavailable(self.media_interface_mtu())
    }

    /// Where this machine's receive work runs (LX-16): the CPUs its media
    /// interface's receive interrupts are delivered to, and the CPUs
    /// LunaLux's receive readers take. Read fresh every call, like the MTU.
    /// `None` off Linux, or when no interface is configured.
    pub(crate) fn receive_cpus(&self) -> Option<lunalux_net::ReceiveCpus> {
        let name = self.interface();
        if name.is_empty() {
            return None;
        }
        lunalux_net::receive_cpus(&name)
    }

    /// This machine's own receiver cap (ADR 0035 decision 4), derived from
    /// [`App::media_interface_mtu`].
    fn media_interface_mtu_cap(&self) -> Option<u32> {
        lunalux_net::max_udp_cap(self.media_interface_mtu())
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

    /// LunaLux Viewer's settings page (V-06), where its windows are made,
    /// named and removed — the port its own file names, or its default.
    pub fn viewer_page(&self) -> String {
        crate::viewer_app::page_url(&self.config_path)
    }

    /// Opens LunaLux Viewer as the operator would from its icon (V-06).
    /// Viewer is an application of its own: it is not this engine's child
    /// and does not close when the engine does.
    pub fn open_viewer_app(&self) -> Result<String, String> {
        self.launcher.open_app(crate::launcher::Binary::Viewer)?;
        Ok("Opening LunaLux Viewer.".to_string())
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
        let mut status = self.node_service.ptp().status();
        // LX-18: not started because its interface has no address yet is
        // waiting, not failing — it starts by itself when the address
        // comes (`crate::startup`).
        if status.enabled && !status.running {
            let config = self.config();
            if let Some(name) = crate::startup::ptp_link(&config) {
                if !crate::startup::look(&name).addressed() {
                    status.note = Some(waiting_note(&name, "PTP starts"));
                }
            }
        }
        status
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
        // N-31: an engine follows its own senders; the patch path's
        // recheck is for every other box.
        let app = Arc::downgrade(self);
        connections.engines_are(move |key| {
            app.upgrade().is_some_and(|app| {
                app.machines()
                    .map(|machines| machines.machines())
                    .unwrap_or_default()
                    .iter()
                    .any(|machine| machine.nmos_name.as_deref() == Some(key))
            })
        });
        *self.connections.lock().unwrap() = Some(connections);
        *self.discovery.lock().unwrap() = Some(directory);
        self.spawn_follow();
        self.spawn_events();
    }

    /// TOOL-09: once every [`crate::events::LOOK_EVERY`], what changed on
    /// this machine — a dropout and its cause, a sender started or
    /// stopped, a route made or broken, PTP, a busy CPU — recorded with
    /// [`lunalux_log::happened`]: always, whether or not the run log is
    /// on, for System → Events. See [`crate::events`].
    fn spawn_events(self: &Arc<Self>) {
        let app = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("bench-events".into())
            .spawn(move || {
                let mut watcher = crate::events::Watcher::default();
                loop {
                    let Some(app) = app.upgrade() else {
                        return;
                    };
                    let look = app.events_look();
                    drop(app);
                    for noted in watcher.look(look) {
                        lunalux_log::happened(noted.what, noted.stream, noted.cause, noted.detail);
                    }
                    std::thread::sleep(crate::events::LOOK_EVERY);
                }
            });
        if let Err(e) = spawned {
            lunalux_log::say!("lunalux-bench: System → Events will stay empty: {e}");
        }
    }

    /// One look of [`App::spawn_events`]'s.
    fn events_look(&self) -> crate::events::Look {
        use crate::events;
        let node = self.node();
        let service = self.node_service();
        let connections = self.connections().ok();
        let group = |d: &(String, u16)| format!("{}:{}", d.0, d.1);
        let receivers = node
            .receiver_states()
            .into_iter()
            .map(|r| {
                // Our own patches name no sender (`sender_id: null`), so
                // the sender is found by the group it sends to.
                let by_group = r
                    .destination
                    .as_ref()
                    .and_then(|d| connections.as_ref()?.sender_sending_to(&group(d)));
                let sender = r
                    .sender_id
                    .clone()
                    .or_else(|| by_group.as_ref().map(|(id, _)| id.clone()));
                events::Receiver {
                    sender_name: r
                        .sender_name
                        .clone()
                        .or_else(|| {
                            let id = r.sender_id.as_deref()?;
                            connections.as_ref()?.sender_name(id)
                        })
                        .or_else(|| by_group.map(|(_, name)| name))
                        .or_else(|| r.destination.as_ref().map(group)),
                    description: r.sdp.as_deref().map(events::fingerprint),
                    key: r.key,
                    label: r.label,
                    receiving: r.receiving,
                    sender,
                }
            })
            .collect();
        let ids: HashMap<String, String> = node
            .sender_keys()
            .into_iter()
            .map(|(key, id)| (key, id.to_string()))
            .collect();
        let senders = node
            .sender_states()
            .into_iter()
            .map(|s| events::Sender {
                id: ids.get(&s.key).cloned(),
                destination: s.destination.as_ref().map(group),
                key: s.key,
                label: s.label,
                transmitting: s.transmitting,
            })
            .collect();
        let ptp = service.ptp().status();
        let ptp = ptp.running.then(|| events::Ptp {
            state: ptp.state.to_string(),
            steps: ptp.steps,
            offset_now_ns: ptp.offset_now_ns,
        });
        let utilization = service.utilization();
        let cpu = utilization
            .as_ref()
            .and_then(|u| u["cpu"]["fraction"].as_f64());
        let busiest = utilization.as_ref().and_then(|u| {
            u["processes"]
                .as_array()?
                .iter()
                .filter_map(|p| Some((p["name"].as_str()?.to_string(), p["cpu_percent"].as_f64()?)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
        });
        events::Look {
            now: Instant::now(),
            receivers,
            reports: service.receiver_reports(),
            senders,
            ptp,
            cpu,
            busiest,
        }
    }

    /// A route follows its sender (N-31): every [`crate::follow::LOOK_EVERY`]
    /// this machine's own senders' transport files are read off its node,
    /// and a sender whose description changed has every receiver listening
    /// to it handed the new one. See [`crate::follow`].
    fn spawn_follow(self: &Arc<Self>) {
        let app = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("bench-follow".into())
            .spawn(move || {
                let mut watch = crate::follow::Watch::default();
                loop {
                    let Some(app) = app.upgrade() else {
                        return;
                    };
                    app.follow_once(&mut watch);
                    drop(app);
                    std::thread::sleep(crate::follow::LOOK_EVERY);
                }
            });
        if let Err(e) = spawned {
            lunalux_log::say!("lunalux-bench: routes will not follow their senders: {e}");
        }
    }

    /// One look of [`App::spawn_follow`]'s.
    fn follow_once(self: &Arc<Self>, watch: &mut crate::follow::Watch) {
        let node = self.node();
        let keys = node.sender_keys();
        let described: Vec<(String, String)> = keys
            .iter()
            .filter_map(|(_, id)| {
                let answer = node.read(&format!("/x-manifest/{id}.sdp"));
                (answer.status == 200).then(|| (id.to_string(), answer.body))
            })
            .collect();
        let roster_moved = watch.roster_moved(described.iter().map(|(id, _)| id.as_str()));
        let changes = watch.look(described);
        let Ok(connections) = self.connections() else {
            return;
        };
        // N-31: a sender that came or went is on the page's next read, not
        // the walk's next pass up to 30 s away — its switch with it.
        if roster_moved {
            connections.refresh_now();
        }
        for change in changes {
            let key = keys
                .iter()
                .find(|(_, id)| id.to_string() == change.sender_id)
                .map(|(key, _)| key.clone())
                .unwrap_or_default();
            if self.held.holds(&key) {
                continue;
            }
            let app = Arc::clone(self);
            let connections = Arc::clone(&connections);
            // Its own thread: a receiver that is slow to answer must not
            // hold up the next sender's change.
            let _ = std::thread::Builder::new()
                .name("bench-follow-patch".into())
                .spawn(move || {
                    let routing = app.routing();
                    let local_media = app.local_media();
                    for line in crate::follow::follow(&connections, &routing, &change, &local_media)
                    {
                        lunalux_log::say!("lunalux-bench: {key}: {line}");
                    }
                });
        }
    }

    /// Starts keeping the list of every other engine on the network, and of
    /// this machine's own walls and Viewer (N-12). Separate from
    /// construction for [`App::spawn_discovery`]'s reason: a test that
    /// builds an `App` must not go asking the developer's network.
    pub fn spawn_machines(self: &Arc<Self>) {
        let machines = crate::network::Machines::start(Arc::downgrade(self));
        *self.machines.lock().unwrap() = Some(Arc::new(machines));
    }

    /// Uses `machines` as the network view — [`crate::network::Machines::fixed`]
    /// in a test that stands its engines up by hand.
    pub fn set_machines(&self, machines: crate::network::Machines) {
        *self.machines.lock().unwrap() = Some(Arc::new(machines));
    }

    /// The network view's worker, once started.
    pub fn machines(&self) -> Option<Arc<crate::network::Machines>> {
        self.machines.lock().unwrap().clone()
    }

    /// This machine's walls and Viewer, as last found.
    pub fn local_apps(&self) -> Vec<crate::network::LocalApp> {
        self.machines()
            .map(|machines| machines.local_apps())
            .unwrap_or_default()
    }

    /// Every node discovery can see right now, for the network view.
    pub fn discovered_nodes(&self) -> Vec<lunalux_nmos::discovery::DiscoveredNode> {
        match self.discovery.lock().unwrap().as_ref() {
            Some(directory) => directory.nodes(),
            None => Vec::new(),
        }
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
    /// channels its Watch window is showing. What "Quit LunaLux" asks about before it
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
            .live_watch_sources()
            .iter()
            .map(|source| source.label().to_string())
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
        if self.nmos_would_start_now() || self.waiting_for().is_some() {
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

    /// A page read the Connections view (N-26): the poll keeps its 5 s
    /// pace while one does, and slows to 30 s when none has for 30 s.
    pub fn connections_watched(&self) {
        if let Some(connections) = self.connections.lock().unwrap().as_ref() {
            connections.watched();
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
        routing.self_note = self.waiting_note().or_else(|| self.stale_address_note());
        routing.network_note = self.network_split_note();
        // R-33: once `self_note` already says the node would start on a
        // restart, `routing.message` — the reason discovery gave for not
        // running, fixed once when the node could not come up at all and
        // never revisited — is stale, and would either repeat the same
        // fact in different words or name whatever the *old* setting got
        // wrong. `self_note` is the fresh half of this machine's own
        // story; here it is also the only half shown.
        if self.nmos_would_start_now() || self.waiting_for().is_some() {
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
                    // On, here, is sending (N-27).
                    source.signal_in = sending.then_some(true);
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
        self.classify_sources(&mut routing);
        crate::connections::judge_signal(&mut routing);
        routing
    }

    /// Says what kind of sender each source is (N-20): this machine's own
    /// from the keys its node registered them under, every other engine's
    /// from that engine's own `/api/v1/engine` document, as the Machines
    /// list last read it. Nothing here asks the network.
    fn classify_sources(&self, routing: &mut Routing) {
        use crate::connections::SourceKind;
        let mut known: HashMap<(String, String), SourceKind> = HashMap::new();
        if let Some(own) = routing.nodes.iter().find(|node| node.is_self) {
            for (key, id) in self.node().sender_keys() {
                let kind = SourceKind::of_key(&key).unwrap_or(SourceKind::Pattern);
                known.insert((own.key.clone(), id.to_string()), kind);
            }
        }
        let machines = self
            .machines()
            .map(|machines| machines.machines())
            .unwrap_or_default();
        let mut engines = Vec::new();
        for machine in machines.iter().filter(|m| !m.is_self) {
            let Some(name) = &machine.nmos_name else {
                continue;
            };
            engines.push(name.clone());
            let senders = machine
                .engine
                .as_ref()
                .and_then(|engine| engine["senders"].as_array().cloned())
                .unwrap_or_default();
            for sender in senders {
                let (Some(id), Some(kind)) = (
                    sender["id"].as_str(),
                    sender["kind"].as_str().and_then(SourceKind::parse),
                ) else {
                    continue;
                };
                known.insert((name.clone(), id.to_string()), kind);
            }
        }
        crate::connections::classify(routing, &known, &engines);
    }

    /// Whether this machine's own sender `id` says it is sending, off its
    /// IS-05 `active` document. [`Node::read`], so a read from the page
    /// never carries out an activation that is due (N-09).
    fn own_sender_sending(&self, id: &str) -> Option<bool> {
        let node = self.node();
        let answer = node.read(&format!(
            "/x-nmos/connection/v1.1/single/senders/{id}/active"
        ));
        if answer.status == 200 {
            return serde_json::from_str::<serde_json::Value>(&answer.body)
                .ok()?
                .get("master_enable")?
                .as_bool();
        }
        // N-31: a sender no controller can start — a row's sound, a
        // terminal pattern — has no IS-05 document of its own, and is on
        // the wire while it is on the node. IS-04 says so, and is the
        // node's word too; without it the row kept the walk's stale answer.
        let answer = node.read(&format!("/x-nmos/node/v1.3/senders/{id}"));
        if answer.status != 200 {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(&answer.body)
            .ok()?
            .get("subscription")?
            .get("active")?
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
    /// The node's `href` and every sender's `manifest_href` are built
    /// from the media interface's address at startup, and
    /// `interfaces/configuration.md`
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
            &self.node_address(),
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
        nmos_would_start_now(&self.node_address(), &crate::node::host(&self.config()))
    }

    /// R-33's one sentence for Settings and `/api/status`: `None` when the
    /// node is running, or when it is not running for a reason the
    /// settings as saved have not fixed — that path already has its own
    /// answer, from `Config::problems` or `nmos_link` itself.
    pub fn nmos_restart_note(&self) -> Option<String> {
        // LX-18: an engine waiting for its card starts the node by itself;
        // telling the operator to restart it would be wrong.
        if let Some(note) = self.waiting_note() {
            return Some(note);
        }
        if !self.nmos_would_start_now() {
            return None;
        }
        Some(restart_to_start_note(
            &self.config().node_interface().unwrap_or_default(),
        ))
    }

    /// The address this machine's node was built with, or was given when
    /// its link first had one (LX-18).
    pub(crate) fn node_address(&self) -> String {
        self.node_address.lock().unwrap().clone()
    }

    /// The interface this engine is waiting on before its node, PTP and
    /// network listeners start (LX-18), when it is waiting.
    pub fn waiting_for(&self) -> Option<String> {
        self.waiting_for.lock().unwrap().clone()
    }

    /// Says which interface the start is waiting on, or that it is not
    /// waiting any more. [`crate::startup::bring_up_network`]'s to set.
    pub(crate) fn set_waiting_for(&self, interface: Option<String>) {
        *self.waiting_for.lock().unwrap() = interface;
    }

    /// The waiting state as Settings and Connections say it.
    fn waiting_note(&self) -> Option<String> {
        self.waiting_for()
            .map(|name| waiting_note(&name, NETWORK_WAITS))
    }

    /// Gives this machine's node the address its NMOS link has now, if the
    /// node was built before the link had one (LX-18) — and only then: a
    /// node that has been served keeps its address (R-24's rule,
    /// [`App::stale_address_note`]).
    pub(crate) fn address_node(&self, config: &Config) {
        let now = crate::node::host(config);
        let mut was = self.node_address.lock().unwrap();
        if *was != "localhost" || now == "localhost" {
            return;
        }
        crate::node::address(&self.node, config, &self.row_groups);
        *self.machine_label.lock().unwrap() = config.node_label(&now);
        *was = now;
    }

    /// Keeps what the network start brought up for the life of the
    /// process.
    pub(crate) fn hold_network(&self, nmos: crate::startup::Nmos) {
        *self.network.lock().unwrap() = Some(nmos);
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
        at_unix_ms: Option<u64>,
    ) -> Result<String, String> {
        let local_media = self.local_media();
        // N-12: "Patch at hh:mm:ss" — the page turns the operator's time
        // into a wall-clock moment, and the receiver switches then.
        let when = at_unix_ms.map_or(
            lunalux_nmos::Activation::Immediate,
            lunalux_nmos::Activation::at_unix_ms,
        );
        self.connections()?.patch_at(
            from_node,
            sender_id,
            to_node,
            receiver_id,
            &local_media,
            follow_audio,
            &when,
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

    /// Turns one sender on or off, from a source row or the API (N-21).
    pub fn switch_sender(&self, node: &str, sender_id: &str, on: bool) -> Result<String, String> {
        self.connections()?.switch(node, sender_id, on)
    }

    /// Turns on every sender of one device that is off (N-21).
    pub fn switch_all_on(&self, node: &str, device_id: &str) -> Result<String, String> {
        self.connections()?.switch_all_on(node, device_id)
    }

    /// The controller, or a sentence saying why there is not one. Not
    /// having looked for devices yet is a state a page can reach by being
    /// quick, so it gets an answer rather than a panic.
    /// A receiver's name on the Connections page, `node · input`.
    pub(crate) fn receiver_name(&self, id: &str) -> Option<String> {
        self.connections().ok()?.receiver_name(id)
    }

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

    /// Re-declares this machine's sources after a Save — its pattern
    /// rows, the one part of its advertised identity an operator reshapes
    /// without restarting (ADR 0024). The node's own label and address are
    /// frozen for the session, because a node that moves mid-session is a
    /// different node to everything watching; its senders are resources on
    /// it, and `ver_snd` is the counter that announces them changing.
    fn reshape_rows(&self, config: &Config) {
        // A row the operator has just deleted takes its NMOS sender with it,
        // and its generator has to go too: a `lunalux-pattern` still running
        // for a row with no card and no advertised sender is packets on the
        // wire that nothing on this machine admits to sending.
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
        // N-29 (ADR 0037): a row just added is offered the first free
        // group of the site's pool, and keeps it.
        let mut handed_out = Vec::new();
        for row in crate::pattern_sender::declared(config, &self.machine_label()) {
            if self.row_groups.get(&row.name).is_some() {
                continue;
            }
            match self.suggest_groups_with(config, &row.label, 1, &handed_out) {
                Ok(suggestion) => {
                    let group = suggestion.groups[0];
                    handed_out.push(*group.ip());
                    self.row_groups.set(&row.name, group);
                    lunalux_log::say!("lunalux-bench: {} was added on {group}.", row.label);
                }
                Err(why) => lunalux_log::say!(
                    "lunalux-bench: {} was added with no free group: {why}",
                    row.label
                ),
            }
        }
        // A row's group may have moved, and the sender's declared transport
        // file has to move with it or a controller routes from an address
        // nothing will ever arrive at.
        crate::pattern_sender::declare(
            &self.node(),
            config,
            &self.machine_label(),
            &self.row_groups,
        );
    }

    /// Hands one change to one of this node's receivers to whoever owns it.
    ///
    /// Every receiver on this node belongs to an application attached
    /// through the node service — a LunaLux Viewer window, a wall tile, an
    /// OBS source — which carries out its own activations (ADR 0022). The
    /// engine has no receivers of its own since V-06: Viewer's windows are
    /// Viewer's, and a receiver nobody claims is nobody's to open a window
    /// for.
    pub fn apply_receiver_change(&self, change: &ReceiverChange) {
        self.node_service.claim_receiver_change(change);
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
        self.apply_sender_change_from(change, "an IS-05 activation");
    }

    /// [`App::apply_sender_change`], saying who asked (N-22): `by` is the
    /// phrase a row's start is logged with — "an IS-05 activation from
    /// 10.0.0.99", or a controller's activation carried out by this node
    /// on its own (a scheduled one coming due, or one from before a
    /// restart).
    pub fn apply_sender_change_from(&self, change: &SenderChange, by: &str) {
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
        // P-10: what the row is set to, when it has been set; the
        // controller's default picture only for a row nobody has. Never a
        // box patch or a window: the controller decides where it goes.
        let mut request = self
            .row_settings(&row.name)
            .map(|mut set| {
                set.channel = String::new();
                set.watch = false;
                set
            })
            .unwrap_or_else(crate::pattern_sender::request);
        request.destination = change
            .destination
            .as_ref()
            .and_then(|(group, port)| Some(SocketAddrV4::new(group.parse().ok()?, *port)));
        if let Err(problem) = self.start_demo_by(row.index, request, by) {
            self.node().sender_transmitting(&change.key, false);
            eprintln!(
                "lunalux-bench: a controller asked for {}: {problem}",
                row.label
            );
        }
    }

    /// Catches up with anything that happened without a request: a
    /// scheduled activation coming due, an application that stopped
    /// renewing its lease, and a pattern sender that started or stopped
    /// from the page rather than from a controller.
    ///
    /// The generator can die on its own, and a node still advertising it
    /// as sending would be lying to every controller watching — nothing
    /// tells us, so this is where it is noticed.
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
            self.apply_receiver_change(&change);
        }
        for change in self.node().due_sender_activations() {
            self.apply_sender_change_from(
                &change,
                "this node carrying out a controller's activation on its own (one \
                 scheduled for now, or one from before LunaLux restarted)",
            );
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
        self.forget_stale_watch_reports();
    }

    /// A channel a Watch window is no longer showing reports nothing any
    /// more (N-14): the session ended, or the set of channels it shows
    /// changed underneath it (M4-14 restarts the one process rather than
    /// opening a second window on a re-pick).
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
    pub fn machine_label(&self) -> String {
        self.machine_label.lock().unwrap().clone()
    }

    /// A standalone Watch window reporting what one of its channels is
    /// receiving (N-14): a Watch window already knows what to show, and
    /// only reports what arrived. `key` is the channel's own label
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
    /// Start this machine's walls and keep them up (MV-14): what a headless
    /// engine does in place of an operator opening them. See
    /// [`crate::walls`].
    pub fn keep_walls_up(self: &Arc<Self>) -> std::io::Result<()> {
        crate::walls::keep_up(
            Arc::clone(&self.launcher),
            self.config_path(),
            self.config().bench.port,
        )
        .map(drop)
    }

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
        self.start_demo_by(row, request, "this engine's own code")
    }

    /// [`App::start_demo`], saying who asked (N-22). Every start of a row
    /// is logged with `by` — the page or the API and from where, an IS-05
    /// activation and from which controller, the restore, the clock
    /// locking — because a row that starts with nobody named is the bug
    /// this line exists to catch.
    pub fn start_demo_by(&self, row: usize, request: DemoRequest, by: &str) -> Result<(), String> {
        let row = self
            .sender_row(row)
            .ok_or_else(|| format!("This machine has no sender {}.", row + 1))?;
        lunalux_log::say!(
            "lunalux-bench: {} is starting, asked for by {by}.",
            row.label
        );
        // ADR 0035 decision 6: every door — the page, a restart, Apply —
        // meets the MTU here. LunaLux never changes it.
        if request.large_packets {
            if let Some(why) = self.large_packets_unavailable() {
                return Err(why);
            }
        }
        // ADR 0037 (N-29): a row's group is its own. A different one — a
        // group typed on its card — is checked against every sender on the
        // network and the reserved groups first, and refused naming who
        // has it unless the operator said to use it anyway (UI-05, N-12).
        if let Some(check) = self.group_refusal(&row, &request) {
            return Err(group_refused(&check));
        }
        // What runs and what is remembered is what was asked: blank is "the
        // row's own group", which the generator's context carries.
        let group = request.destination.unwrap_or_else(|| self.row_group(&row));
        let mut request = request;
        request.use_anyway = false;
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
        // Whichever door started it, a restart puts it back (N-11), and the
        // row stays set to it after a Stop (P-10).
        self.started.remember(&context.row.name, &request);
        self.row_settings.remember(&context.row.name, &request);
        self.row_groups.set(&context.row.name, group);
        *current = Some(demo::spawn(context, request));
        Ok(())
    }

    /// Everything a session of row `row` runs with, as the settings stand.
    fn demo_context(&self, row: crate::pattern_sender::Row) -> demo::DemoContext {
        let row_group = self.row_group(&row);
        let (device, interface, results, interface_bindings, ptp) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.device.clone(),
                interface_of(&settings.config),
                settings.results.clone(),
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
            row_group,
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
        self.apply_demo_by(row, request, "this engine's own code")
    }

    /// [`App::apply_demo`], saying who asked (N-22): see
    /// [`App::start_demo_by`].
    pub fn apply_demo_by(
        self: &Arc<Self>,
        row: usize,
        request: DemoRequest,
        by: &str,
    ) -> Result<String, String> {
        let Some(this) = self.sender_row(row) else {
            return Err(format!("This machine has no sender {}.", row + 1));
        };
        // N-29: a group refused before anything stops, so a refused Apply
        // leaves the row sending as it was.
        if let Some(check) = self.group_refusal(&this, &request) {
            return Err(group_refused(&check));
        }
        let live = self.demo_sending_named(&this.name);
        // N-31: this row's routes are Apply's to move until the new stream
        // is checked — the follower would otherwise hand the same receivers
        // the same file a second time, and a re-patch is a re-join.
        let hold = (
            self.held.during(&this.key),
            self.held.during(&this.sound_key()),
        );
        // P-10: a change of the row's own sound alone leaves its picture
        // exactly as it is — no restart, no black.
        if let Some(handle) = self.demo_handle_named(&this.name) {
            let running = handle.snapshot();
            if running.phase == demo::DemoPhase::Live
                && running.request.only_sound_differs(&request)
            {
                return self.apply_sound(&this, &handle, request, by);
            }
        }
        // Asked before the stop, while the routing view still shows who is
        // listening. A route is found by what the receiver is listening
        // to, and the group does not change with the picture. An idle row
        // is still listened to: a receiver keeps its route when the sender
        // stops.
        let routing = self.routing();
        let routes = routes_to_restore(&routing, &this.label);
        // ADR 0035 decision 5: large packets are refused while anything
        // routed to this row has not said it takes them — a converter
        // would be handed a description it drops every packet of. Before
        // the stop, so the row keeps sending as it was.
        if request.large_packets {
            if let Some(why) = large_packets_refused_by(&routing, &routes) {
                return Err(why);
            }
        }
        let restarted = if live { "restarted" } else { "is starting" };
        if routes.is_empty() {
            if live {
                self.stop_demo_named(&this.name);
            }
            self.start_demo_by(row, request, by)?;
            return Ok(format!("{} {restarted} with these settings.", this.name));
        }
        // N-31: a PTP row described while the clock is settling would be
        // described free-running, then start on PTP once it locks — black
        // for the whole wait, and every receiver patched a second time with
        // the real file (bench day 3: 12 s of black, then a hit ~20 s in).
        // So the clock is waited for here, with the old stream still up.
        let context = self.demo_context(this.clone());
        if context.ptp && !demo::host_clock_locked() {
            let deadline = Instant::now() + context.ptp_lock_wait;
            while !demo::host_clock_locked() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        // Described before the stop: `--sdp-only` sends nothing, and the
        // old stream keeps the picture up while it runs.
        let predicted = match demo::predict_sdp(&context, &request) {
            // The picture's half: the sound is a sender of its own, and is
            // followed once it is on the wire (P-10).
            Ok(sdp) => demo::picture_part(&sdp),
            Err(problem) => {
                return self.apply_patching_after(&this, request, routes, &problem, by, hold)
            }
        };
        let began = Instant::now();
        if live {
            self.stop_demo_named(&this.name);
        }
        let stopped = began.elapsed();
        let outcomes = self.repatch_all(&routes, &predicted);
        let patched = began.elapsed() - stopped;
        self.start_demo_by(row, request, by)?;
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
            .spawn(move || {
                let _hold = hold;
                app.confirm_description(&name, &predicted, &routes, began, live)
            })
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
        by: &str,
        hold: (crate::follow::HeldGuard, crate::follow::HeldGuard),
    ) -> Result<String, String> {
        if self.demo_sending_named(&this.name) {
            self.stop_demo_named(&this.name);
        }
        self.start_demo_by(this.index, request, by)?;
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
            .spawn(move || {
                let _hold = hold;
                app.restore_routes(&name, &routes)
            })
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
                        connections.repatch_picture(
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
        let real = demo::picture_part(&real);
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
            return;
        }
        // The picture's receivers were patched picture-only, so the sound
        // follows now that it is on the wire — or, if the row has none any
        // more, the inputs that followed it are unpatched (N-16).
        if handle.snapshot().request.tone.is_some() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while handle.snapshot().sound_sdp.is_none()
                && !handle.is_finished()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        for line in self.follow_sound_of(routes) {
            handle.note(line);
        }
    }

    /// Every picture route in `routes` carries its row's sound again, as it
    /// stands on the node now (P-10). One sentence each, for the row's log.
    fn follow_sound_of(&self, routes: &[RouteBack]) -> Vec<String> {
        let connections = match self.connections() {
            Ok(connections) => connections,
            Err(problem) => return vec![problem],
        };
        routes
            .iter()
            .filter_map(|route| {
                match connections.follow_sound(
                    &route.from_node,
                    &route.sender_id,
                    &route.to_node,
                    &route.receiver_id,
                ) {
                    Ok((_, message)) if message.is_empty() => None,
                    Ok((_, message)) => Some(message),
                    Err(problem) => Some(format!(
                        "The sound could not follow to {}: {problem}",
                        route.receiver_name
                    )),
                }
            })
            .collect()
    }

    /// Apply when only the row's own sound changed (P-10): Tone off, Tone
    /// on, or its shape. The picture's process, sender and routes are not
    /// touched.
    ///
    /// - **Off:** every input listening to the sound is unpatched (N-16's
    ///   rule, rather than left on a silent group), then the sound stops and
    ///   its sender leaves the node.
    /// - **On:** the sound starts beside the picture, its sender comes back
    ///   on the node, and every input that carries the picture's sound
    ///   follows it again — the converter plays it with no re-patch by hand.
    /// - **Changed:** the same, the sound restarted in its new shape; an
    ///   input routed to the sound on its own is handed the new file.
    fn apply_sound(
        self: &Arc<Self>,
        this: &crate::pattern_sender::Row,
        handle: &Arc<demo::DemoHandle>,
        request: DemoRequest,
        by: &str,
    ) -> Result<String, String> {
        lunalux_log::say!(
            "lunalux-bench: {}'s sound is changing, asked for by {by}.",
            this.label
        );
        let context = self.demo_context(this.clone());
        let began = Instant::now();
        let connections = self.connections().ok();
        let self_key = self
            .routing()
            .nodes
            .iter()
            .find(|node| node.is_self)
            .map(|node| node.key.clone());
        let sound_id = self
            .node()
            .sender_keys()
            .into_iter()
            .find(|(key, _)| *key == this.sound_key())
            .map(|(_, id)| id.to_string());
        let listening = match (&connections, &self_key, &sound_id) {
            (Some(connections), Some(node), Some(id)) => connections.listening_to(node, id),
            _ => Vec::new(),
        };
        let sentence = match request.separate_sound() {
            None => {
                let why = format!("{} sends no sound now.", this.name);
                for (to_node, receiver_id) in &listening {
                    if let Some(connections) = &connections {
                        handle.note(match connections.drop_sound(to_node, receiver_id, &why) {
                            Ok(message) => message,
                            Err(problem) => format!(
                                "Could not unpatch an input listening to its sound: {problem}"
                            ),
                        });
                    }
                }
                demo::stop_sound(&context, handle);
                let mut sentence =
                    format!("{}'s sound is off; its picture was not touched.", this.name);
                match listening.len() {
                    0 => {}
                    1 => sentence.push_str(" The input listening to it was unpatched."),
                    n => sentence
                        .push_str(&format!(" The {n} inputs listening to it were unpatched.")),
                }
                sentence
            }
            Some(_) => {
                let sdp = demo::start_sound(&context, handle, &request)
                    .map_err(|problem| format!("{}'s sound did not start: {problem}", this.name))?;
                let routes = routes_to_restore(&self.routing(), &this.label);
                let mut fed = Vec::new();
                if let Some(connections) = &connections {
                    for route in &routes {
                        match connections.follow_sound(
                            &route.from_node,
                            &route.sender_id,
                            &route.to_node,
                            &route.receiver_id,
                        ) {
                            Ok((audio, message)) => {
                                if let Some(audio) = audio {
                                    fed.push((route.to_node.clone(), audio));
                                }
                                if !message.is_empty() {
                                    handle.note(message);
                                }
                            }
                            Err(problem) => handle.note(format!(
                                "The sound could not follow to {}: {problem}",
                                route.receiver_name
                            )),
                        }
                    }
                    // Routed to the sound on its own: the new file, since
                    // the shape may have changed under it.
                    let local_media = self.local_media();
                    for (to_node, receiver_id) in
                        listening.iter().filter(|pair| !fed.contains(pair))
                    {
                        if let (Some(node), Some(id)) = (&self_key, &sound_id) {
                            handle.note(
                                match connections.repatch(
                                    node,
                                    id,
                                    to_node,
                                    receiver_id,
                                    &sdp,
                                    &local_media,
                                ) {
                                    Ok(message) => message,
                                    Err(problem) => {
                                        format!("Could not hand an input the new sound: {problem}")
                                    }
                                },
                            );
                        }
                    }
                }
                let mut sentence = format!(
                    "{}'s sound is on in {}; its picture was not touched.",
                    this.name,
                    millis(began.elapsed())
                );
                match fed.len() {
                    0 => {}
                    1 => sentence
                        .push_str(" It followed to the input that carries its picture's sound."),
                    n => sentence.push_str(&format!(
                        " It followed to the {n} inputs that carry its picture's sound."
                    )),
                }
                sentence
            }
        };
        if self.started.get(&this.name).is_some() {
            self.started.remember(&this.name, &request);
        }
        self.row_settings.remember(&this.name, &request);
        Ok(sentence)
    }

    /// Row `row`'s own group (N-29, ADR 0037): chosen when it was added,
    /// changed only by a Start or Apply that was checked first.
    pub fn row_group(&self, row: &crate::pattern_sender::Row) -> SocketAddrV4 {
        self.row_groups
            .group_of(&self.config(), &row.name, row.index)
    }

    /// Every sender on this network with its group (N-29): what Groups in
    /// use lists and what a group is checked against.
    ///
    /// This machine's own node is read live, never as the Connections
    /// view last saw it: a row started a moment ago is already there, and
    /// it is there with no discovery running at all.
    pub fn senders_on_network(&self) -> Vec<crate::network::OnNetwork> {
        let machines = self.machines();
        let list = machines.as_ref().map(|m| m.machines()).unwrap_or_default();
        let mut routing = self.routing();
        // What the view knows that the transport file does not (N-20).
        let large: Vec<String> = routing
            .nodes
            .iter()
            .filter(|node| node.is_self)
            .flat_map(|node| node.devices.iter().flat_map(|d| &d.sources))
            .filter(|source| crate::connections::is_large(source.max_udp))
            .map(|source| source.id.clone())
            .collect();
        routing.nodes.retain(|node| !node.is_self);
        let machine = self.machine_label();
        let mut senders: Vec<crate::network::OnNetwork> = crate::groups::advertised(&self.node)
            .into_iter()
            .map(|own| crate::network::OnNetwork {
                group: own.destination,
                node: machine.clone(),
                sending: self.own_sender_sending(&own.id),
                essence: own.essence.to_string(),
                lunalux: true,
                large_packets: large.contains(&own.id),
                sender: own.label,
            })
            .collect();
        senders.extend(crate::network::senders_on_network(&routing, &list));
        senders
    }

    /// What the network says about `group` for the sender called `asking`
    /// (ADR 0037): every other sender on any port of it — LunaLux's and
    /// every other IS-04 device's, sending or not — and the reserved span
    /// it falls in.
    ///
    /// `asking` is the sender's own label, with or without this machine in
    /// front: an app on this node — a wall's output, the OBS output — has
    /// the machine put there by the node service, and is never in its own
    /// way.
    pub fn check_group(&self, group: SocketAddrV4, asking: &str) -> GroupCheck {
        let config = self.config();
        let asking = crate::connections::called(&self.machine_label(), asking);
        GroupCheck {
            group,
            in_use_by: crate::network::holders_of(&self.senders_on_network(), *group.ip(), &asking),
            reserved: config
                .send
                .reserved_span(*group.ip())
                .map(|span| span.to_string()),
            unchecked: self.network_unread(),
        }
    }

    /// Why the network cannot be checked yet, or `None` (N-29): discovery
    /// is looking but has found nobody, and this engine started less than
    /// [`NETWORK_READ_WITHIN`] ago — it takes about that long to find the
    /// rest of the bench. A check then would read "free" without having
    /// looked; N-29's first network run started a row on the-brain's group
    /// exactly so. A machine with discovery off (manual paths, no NMOS
    /// link) is not held up: its own senders and the reserved groups are
    /// all there is to check, and they are checked.
    fn network_unread(&self) -> Option<String> {
        let routing = self.routing();
        let found_someone = routing.nodes.iter().any(|node| !node.is_self);
        (routing.running && !found_someone && self.born.elapsed() < NETWORK_READ_WITHIN)
            .then(|| "the network is still being read.\nTry again in a few seconds.".to_string())
    }

    /// `count` free groups of the site's pool for the sender called
    /// `asking`, lowest first (ADR 0037): no sender on the network on any
    /// port of them, not reserved, and not one of this machine's rows'.
    pub fn suggest_groups(&self, asking: &str, count: usize) -> Result<GroupSuggestion, String> {
        self.suggest_groups_with(&self.config(), asking, count, &[])
    }

    /// [`App::suggest_groups`] against `config`, keeping clear of `also` —
    /// groups handed out a moment ago that nothing advertises yet.
    fn suggest_groups_with(
        &self,
        config: &Config,
        asking: &str,
        count: usize,
        also: &[Ipv4Addr],
    ) -> Result<GroupSuggestion, String> {
        let senders = self.senders_on_network();
        let asking = crate::connections::called(&self.machine_label(), asking);
        let asking = asking.as_str();
        let rows: Vec<Ipv4Addr> = config
            .sender_rows()
            .iter()
            .filter_map(|name| self.row_groups.get(name))
            .map(|group| *group.ip())
            .collect();
        let pool = &config.send.groups;
        let groups: Vec<SocketAddrV4> = pool
            .groups()
            .filter(|group| {
                !also.contains(group)
                    && !rows.contains(group)
                    && config.send.reserved_span(*group).is_none()
                    && crate::network::holders_of(&senders, *group, asking).is_empty()
            })
            .take(count)
            .map(|group| SocketAddrV4::new(group, pool.port))
            .collect();
        if groups.len() < count {
            return Err(format!(
                "No free group is left in {}.\nWiden it in Settings, or type a group.",
                pool.describe()
            ));
        }
        Ok(GroupSuggestion {
            groups,
            pool: pool.describe(),
        })
    }

    /// Why row `row` may not take `request`'s group, or `None` when it may
    /// (ADR 0037): the check, run only when the group is a change — a row
    /// is never refused its own group — and passed over when the operator
    /// said to use it anyway.
    pub fn group_refusal(
        &self,
        row: &crate::pattern_sender::Row,
        request: &DemoRequest,
    ) -> Option<GroupCheck> {
        let wanted = request.destination?;
        if request.use_anyway || wanted == self.row_group(row) {
            return None;
        }
        let check = self.check_group(wanted, &row.label);
        (!check.is_free()).then_some(check)
    }

    /// What row `name` is set to (P-10): the request it was last started
    /// or applied with, kept through its Stop and across a restart. `None`
    /// for a row nobody has set.
    pub fn row_settings(&self, name: &str) -> Option<DemoRequest> {
        if !self.sender_rows().iter().any(|row| row.name == name) {
            return None;
        }
        DemoRequest::from_page(&self.row_settings.get(name)?).ok()
    }

    /// Who is receiving row `row` now, by name, as the routing view says
    /// (P-10): the row's status comes from the node, so a receiver patched
    /// over NMOS is named rather than "no box was patched".
    pub fn row_receivers(&self, row: &crate::pattern_sender::Row) -> Vec<String> {
        let routing = self.routing();
        let mut names: Vec<String> = routes_to_restore(&routing, &row.label)
            .into_iter()
            .map(|route| route.receiver_name)
            .collect();
        for route in routes_to_restore(&routing, &row.sound_label()) {
            // Its sound beside its picture on one device reads as one.
            let device_has_picture = names.iter().any(|name| {
                name.rsplit_once(" on ").map(|(_, node)| node)
                    == route
                        .receiver_name
                        .rsplit_once(" on ")
                        .map(|(_, node)| node)
            });
            if !device_has_picture && !names.contains(&route.receiver_name) {
                names.push(route.receiver_name);
            }
        }
        names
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
            if let Err(problem) = self.apply_demo_by(
                row.index,
                state.request,
                "this machine's PTP clock locking (a row that started free-running moves onto it)",
            ) {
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
                None,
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
        // The operator's Stop is deliberate, so a restart leaves it off —
        // this engine's list, and the node's memory of a controller having
        // started it (N-22: the-brain's rows came back on every restart
        // from exactly that memory, with nothing in this list at all).
        self.started.forget(&row.name);
        self.node().sender_stopped(&row.key);
        lunalux_log::say!(
            "lunalux-bench: {} stopped by the operator; it stays stopped across a restart.",
            row.label
        );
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
        let started = self.started.rows();
        // N-22: a row not in this list was stopped — by the operator, or a
        // controller — or never started. Whatever a controller once started
        // it with and this node still remembers is older than that Stop,
        // so it is forgotten here, before the first tick carries it out.
        // (A node file written by an engine before N-22 holds exactly such
        // starts: the page's Stop did not reach it.)
        for row in &rows {
            if started.iter().all(|(name, _)| *name != row.name)
                && self.node().sender_stopped(&row.key)
            {
                lunalux_log::say!(
                    "lunalux-bench: {} was stopped when LunaLux last stopped, so it stays \
                     stopped. A controller's earlier start of it is forgotten.",
                    row.label
                );
            }
        }
        for (name, page) in started {
            let Some(row) = rows.iter().find(|row| row.name == name) else {
                // Deleted from the settings file while Bench was not
                // running. The reshape would have forgotten it; so does this.
                self.started.forget(&name);
                continue;
            };
            if self.demo_sending_named(&row.name) {
                continue;
            }
            let started = DemoRequest::from_page(&page).and_then(|request| {
                self.start_demo_by(
                    row.index,
                    request,
                    "the restore (it was sending when LunaLux last stopped)",
                )
            });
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
        crate::pattern_sender::declared(&self.config(), &self.machine_label())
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
        // The pattern rows are the one part of this machine's advertised
        // identity an operator reshapes without restarting (ADR 0024).
        self.reshape_rows(&requested);
        // The clock follows the save, like the rows do and unlike the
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

    /// Sets this machine's site token (N-12, ADR 0033 §4) — empty clears
    /// it, and then no other machine may open this one's Settings. Takes
    /// effect at once: the door reads it on every request.
    pub fn set_site_token(&self, token: &str) -> Result<String, String> {
        let token = crate::network::site_token_to_store(token)?;
        let config = {
            let mut settings = self.settings.lock().unwrap();
            settings.config.bench.site_token = token.clone();
            settings.config.clone()
        };
        config.write(&self.config_path).map_err(|e| {
            format!(
                "The token is set until LunaLux quits, but {} could not be updated: {e}",
                self.config_path.display()
            )
        })?;
        Ok(if token.is_empty() {
            "No site token. Other machines cannot open this one's Settings.".to_string()
        } else {
            "Site token saved.\nSet the same one on every other machine.".to_string()
        })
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

/// LX-18's sentence for an engine waiting for its card. What waits starts
/// by itself when `interface` has an address, so there is nothing to
/// restart. `what` is what waits, and its verb: "PTP starts".
fn waiting_note(interface: &str, what: &str) -> String {
    match crate::startup::look(interface).exists {
        true => {
            format!("Waiting for {interface}: it has no IPv4 address yet. {what} when it has one.")
        }
        false => format!(
            "Waiting for {interface}: it is not on this machine yet. {what} when it is here \
             with an address."
        ),
    }
}

/// What waits for the NMOS link, as [`waiting_note`] says it.
const NETWORK_WAITS: &str = "The node, PTP and the network listeners start";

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
/// the description is checked *before* anything already showing is stopped
/// (R-35): nonsense must not be able to blank a working picture on its way
/// to being refused.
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

/// The largest datagram a large-packet sender declares (ADR 0035): its
/// budget, the RTP header and the UDP header — `MAXUDP=8020`.
const LARGE_PACKET_MAX_UDP: u32 =
    (lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET + st2110_core::rtp::FIXED_HEADER_LEN + 8) as u32;

/// How long discovery is given to find the rest of the network before a
/// machine that has found nobody is taken to be alone (N-29). Measured on
/// the bench: a fresh engine on prawnstar found the converters, lab-brat
/// and the-brain at 26–31 s.
const NETWORK_READ_WITHIN: Duration = Duration::from_secs(45);

/// A refused group as the page says it (N-29): who has it, then what to
/// do. Short lines — the page offers "Use it anyway" beside it.
pub(crate) fn group_refused(check: &GroupCheck) -> String {
    format!(
        "{}\nPick another group, or use it anyway.",
        check.sentence()
    )
}

/// This engine's answers to the node service's group questions (N-29).
struct EngineGroups(std::sync::Weak<App>);

impl lunalux_node_service::GroupOracle for EngineGroups {
    fn suggest(&self, asking: &str, count: usize) -> Result<GroupSuggestion, String> {
        let app = self.0.upgrade().ok_or("LunaLux is shutting down.")?;
        app.suggest_groups(asking, count)
    }

    fn check(&self, group: SocketAddrV4, asking: &str) -> GroupCheck {
        match self.0.upgrade() {
            Some(app) => app.check_group(group, asking),
            None => GroupCheck {
                group,
                in_use_by: Vec::new(),
                reserved: None,
                unchecked: Some("LunaLux is shutting down.".to_string()),
            },
        }
    }
}

/// The sentence a machine whose media interface is below a jumbo MTU gives
/// for not sending large packets (ADR 0035 decision 6), or `None` when it
/// can. An MTU nobody could read is not refused on.
pub(crate) fn large_packets_unavailable(mtu: Option<u32>) -> Option<String> {
    let mtu = mtu?;
    (mtu < lunalux_net::JUMBO_MTU).then(|| {
        format!(
            "This machine's network card is set to {mtu}.\nSet it to {} in the system's \
             network settings.",
            lunalux_net::JUMBO_MTU
        )
    })
}

/// Why a row's large packets cannot go to the receivers routed to it, when
/// one of them has not said it takes them (ADR 0035 decision 5) — every
/// one named.
fn large_packets_refused_by(routing: &Routing, routes: &[RouteBack]) -> Option<String> {
    let refused: Vec<&str> = routes
        .iter()
        .filter(|route| {
            let cap = routing
                .nodes
                .iter()
                .filter(|node| node.key == route.to_node)
                .flat_map(|node| node.devices.iter().flat_map(|d| &d.destinations))
                .find(|destination| destination.id == route.receiver_id)
                .and_then(|destination| destination.max_udp);
            cap.unwrap_or(lunalux_nmos::STANDARD_UDP_SIZE_LIMIT) < LARGE_PACKET_MAX_UDP
        })
        .map(|route| route.receiver_name.as_str())
        .collect();
    if refused.is_empty() {
        return None;
    }
    let (names, takes, them) = match refused.as_slice() {
        [one] => (one.to_string(), "takes", "it"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "take", "them"),
        [] => unreachable!(),
    };
    Some(format!(
        "{names} {takes} standard-size packets only.\nUnpatch {them} first, or leave large \
         packets off."
    ))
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
                receiver_name: crate::connections::called(&node.label, &destination.name),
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
            signal_in: Some(true),
            received_by: Vec::new(),
            kind: crate::connections::SourceKind::ThirdParty,
            max_udp: None,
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
            signal_reason: None,
            two_senders: false,
            broken: None,
            max_udp: None,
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

    // --- N-20: large packets --------------------------------------------

    /// ADR 0035 decision 6: a media interface at 1500 greys the setting
    /// with the sentence the brief gives; a jumbo one, or one whose MTU
    /// could not be read, does not.
    #[test]
    fn large_packets_are_unavailable_below_a_jumbo_mtu_and_say_why() {
        assert_eq!(
            large_packets_unavailable(Some(1500)).as_deref(),
            Some(
                "This machine's network card is set to 1500.\nSet it to 9000 in the system's \
                 network settings."
            )
        );
        assert!(large_packets_unavailable(Some(8999)).is_some());
        assert_eq!(large_packets_unavailable(Some(9000)), None);
        assert_eq!(large_packets_unavailable(None), None);
    }

    /// ADR 0035 decision 5 at Apply: a row routed to a converter (which
    /// says nothing, so takes 1460) cannot turn large packets on; routed
    /// only to a tile that advertised the extended limit, it can.
    #[test]
    fn large_packets_are_refused_while_a_receiver_that_cannot_take_them_is_routed() {
        let mut tile = destination("t1", "Tile 1", "video", Some(("me", "s1")));
        tile.max_udp = Some(8960);
        let routing = Routing {
            nodes: vec![
                node("me", true, vec![source("s1", "Mac.Bars")], vec![]),
                node(
                    "box",
                    false,
                    vec![],
                    vec![destination("v1", "SDI 1", "video", Some(("me", "s1")))],
                ),
                node("wall", false, vec![], vec![tile]),
            ],
            ..Routing::default()
        };
        let routes = routes_to_restore(&routing, "Mac.Bars");
        assert_eq!(routes.len(), 2);
        let why = large_packets_refused_by(&routing, &routes).expect("the converter refuses");
        assert_eq!(
            why,
            "box · SDI 1 takes standard-size packets only.\nUnpatch it first, or leave large \
             packets off."
        );
        let to_tile: Vec<RouteBack> = routes.into_iter().filter(|r| r.to_node == "wall").collect();
        assert_eq!(large_packets_refused_by(&routing, &to_tile), None);
        assert_eq!(LARGE_PACKET_MAX_UDP, 8020);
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
