//! Bringing this machine's NMOS presence up: the node, its advertisement,
//! and the search for everybody else's.
//!
//! This exists because it was written twice and only once — `main.rs` (the
//! CLI) did all three, and `bin/app_macos.rs` (the `.app` an operator
//! actually double-clicks) did none of them, so **every NMOS feature M6
//! built was absent from the shipped product** while passing every test,
//! because the tests and every session drove the CLI. The NMOS tab said
//! "not looking", nothing could route to the machine, and nothing on the
//! network could see it.
//!
//! The lesson is the same one R-19 taught about the viewer: a second entry
//! point is a second product. So there is one function, both callers use
//! it, and a test asserts the `.app` calls it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use lunalux_config::Config;
use lunalux_nmos::registration::{Registrar, RegistrarConfig, RegistryAddress};

use crate::advertise::Advertisement;
use crate::app::App;
use crate::discovery::NodeDirectory;

/// What came up, and anything worth telling the operator about it.
pub struct Nmos {
    /// Whether this machine is serving its Node API at all.
    pub serving: bool,
    /// The address the Node API is served on, when it is — the NMOS link's
    /// address, never `0.0.0.0` (ADR 0020 §4).
    pub address: Option<SocketAddr>,
    /// Held for the life of the process — dropping it withdraws the
    /// service, so the caller must keep it.
    pub advertisement: Option<Arc<Advertisement>>,
    /// This machine's own registry, when one was asked for (ADR 0021
    /// situation 2). `None` — the default — means this machine hosts no
    /// registry, which is the right answer on a plant that has one.
    pub registry: Option<Arc<lunalux_nmos_registry::Registry>>,
    /// Where that registry is served, when it is.
    pub registry_address: Option<SocketAddr>,
    /// Held for the life of the process, like the node's: dropping it
    /// withdraws the registry from DNS-SD.
    pub registry_advertisement: Option<Arc<crate::registry::Advertisement>>,
    /// Sentences for a log or a console, in the order they happened.
    /// Never fatal: a bench with no NMOS is still a measurement tool.
    pub notes: Vec<String>,
}

/// What [`bring_up_network`] did and said, for a console's banner.
#[derive(Debug, Default)]
pub struct Started {
    /// Sentences for a log or a console, in the order they happened.
    pub notes: Vec<String>,
    /// The interface the node, PTP and the network listeners are waiting
    /// for, when they are (LX-18). They start by themselves.
    pub waiting_for: Option<String>,
    /// Where the Node API is served, once it is.
    pub node_address: Option<SocketAddr>,
    /// The name the node is advertised under, once it is.
    pub advertised_as: Option<String>,
    /// Where this machine's own registry is served, when it hosts one.
    pub registry_address: Option<SocketAddr>,
}

/// Where an interface named in the settings stands, for starting on it
/// (LX-18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Look {
    /// It is on this machine.
    pub(crate) exists: bool,
    /// Its first IPv4 address, when it has one.
    pub(crate) address: Option<Ipv4Addr>,
    /// Up, with a link.
    pub(crate) carrier: bool,
}

impl Look {
    /// It has an address to bind, join and advertise on.
    pub(crate) fn addressed(&self) -> bool {
        self.address.is_some()
    }

    /// Addressed, with a link: what a dropped link comes back to.
    fn up(&self) -> bool {
        self.addressed() && self.carrier
    }
}

/// Looks at the interface called `name` now.
pub(crate) fn look(name: &str) -> Look {
    match lunalux_net::find_interface(name).ok().flatten() {
        Some(interface) => Look {
            exists: true,
            address: interface.primary_ipv4(),
            carrier: interface.flags.is_up && interface.flags.is_running,
        },
        None => Look::default(),
    }
}

/// The interface PTP follows on when it is on: its own link, else the
/// media network — the same answer the supervisor gives itself.
pub(crate) fn ptp_link(config: &Config) -> Option<String> {
    if !config.ptp.enabled {
        return None;
    }
    config
        .ptp
        .interface
        .clone()
        .or_else(|| config.interface(None))
        .filter(|name| !name.trim().is_empty())
}

/// How often the card is looked at while something waits for it: well
/// inside LX-18's two seconds.
const WAITING_TICK: Duration = Duration::from_millis(250);

/// How often it is looked at once everything is up, for a link that drops.
const WATCH_TICK: Duration = Duration::from_secs(1);

/// How long PTP has, after its link comes back, to hear its grandmaster
/// again before it is started afresh. ST 2059-2 announces four times a
/// second.
const PTP_GRACE: Duration = Duration::from_secs(5);

/// What the card watcher reads an interface with — [`look`], or a test's
/// stand-in.
type Looker = Arc<dyn Fn(&str) -> Look + Send + Sync>;

/// What runs once this machine's node is up.
type ThenUp = Box<dyn FnOnce(&Arc<App>) + Send>;

/// Brings this machine's clock and NMOS presence up — now, or as soon as
/// the interface they need has an address (LX-18) — and keeps them up when
/// that interface's link drops and comes back.
///
/// the-brain came back from a power cut deaf: its engine started three
/// seconds before `ens6` had an address, said so once, and never looked
/// again. So a configured interface that is not here yet, or has no IPv4
/// address yet, is **waited for**: said once, then [`bring_up_ptp`] and
/// [`bring_up_nmos`] run the moment it has one, with no restart. Settings
/// says "Waiting for ens6" meanwhile. A node that was built on `localhost`
/// for want of an address takes that first address before it is served
/// ([`App::address_node`]); one already served keeps R-24's rule.
///
/// Every tick reads the settings as saved, so a link the operator chooses
/// while the engine waits is the one it starts on.
///
/// After that the same thread watches for a link that drops and returns
/// (a ring change, a cable out for a second). The node's sockets are bound
/// to the address and outlive it; PTP is started again if it does not hear
/// its grandmaster within [`PTP_GRACE`] of the link's return, or if it
/// never started.
///
/// `then` runs once the node is up, on this thread or the watcher's: a
/// headless engine starts its walls there. `who` prefixes the watcher's
/// lines in the journal.
pub fn bring_up_network(
    app: &Arc<App>,
    config: &Config,
    registry_port: Option<u16>,
    who: &'static str,
    then: impl FnOnce(&Arc<App>) + Send + 'static,
) -> Started {
    bring_up_network_with(
        app,
        config,
        registry_port,
        who,
        Box::new(then),
        Arc::new(look),
    )
}

fn bring_up_network_with(
    app: &Arc<App>,
    config: &Config,
    registry_port: Option<u16>,
    who: &'static str,
    then: ThenUp,
    looker: Looker,
) -> Started {
    let mut started = Started::default();

    // The clock before NMOS (ADR 0030 §2). Applied either way, so the
    // supervisor holds the settings; a clock whose interface has no
    // address is waiting rather than failing, and says that instead.
    let ptp_waits = ptp_link(config).filter(|name| !looker(name).addressed());
    let ptp_notes = bring_up_ptp(app, config);
    match &ptp_waits {
        Some(name) => started.notes.push(format!(
            "ptp waiting for {name}: it has no IPv4 address yet — the clock starts when it has one"
        )),
        None => started.notes.extend(ptp_notes),
    }

    let nmos_waits = config
        .node_interface()
        .filter(|name| !looker(name).addressed());
    let then = match &nmos_waits {
        None => {
            let nmos = bring_up_nmos(app, config, registry_port);
            started.take(&nmos);
            app.hold_network(nmos);
            then(app);
            None
        }
        Some(name) => {
            app.set_waiting_for(Some(name.clone()));
            let note = app
                .nmos_restart_note()
                .unwrap_or_else(|| format!("Waiting for {name}."));
            // The page lists this machine's own walls while it waits, and
            // says why it is not looking at the network.
            app.spawn_machines();
            app.spawn_discovery(NodeDirectory::not_looking(note.clone()));
            started.notes.push(note);
            started.waiting_for = Some(name.clone());
            Some(then)
        }
    };

    let watcher = Watcher {
        app: Arc::downgrade(app),
        registry_port,
        who,
        then,
        looker,
        ptp: PtpWatch::started(ptp_waits.is_none()),
        link: None,
    };
    if let Err(e) = std::thread::Builder::new()
        .name("lunalux-card".into())
        .spawn(move || watcher.run())
    {
        started
            .notes
            .push(format!("nothing is watching the media interface ({e})"));
    }
    started
}

impl Started {
    fn take(&mut self, nmos: &Nmos) {
        self.notes.extend(nmos.notes.iter().cloned());
        self.node_address = nmos.address;
        self.advertised_as = nmos
            .advertisement
            .as_ref()
            .map(|advertisement| advertisement.advertised_name().to_string());
        self.registry_address = nmos.registry_address;
    }
}

/// The thread [`bring_up_network`] leaves behind: it starts what waited,
/// and keeps PTP up across a link that drops and returns.
struct Watcher {
    app: Weak<App>,
    registry_port: Option<u16>,
    who: &'static str,
    /// What runs once the node is up — `Some` while the node waits.
    then: Option<ThenUp>,
    looker: Looker,
    ptp: PtpWatch,
    /// The NMOS link as last seen, for saying when it drops and returns.
    link: Option<Look>,
}

impl Watcher {
    fn run(mut self) {
        loop {
            std::thread::sleep(if self.then.is_some() || self.ptp.up == Some(false) {
                WAITING_TICK
            } else {
                WATCH_TICK
            });
            // A test's `App` going away ends the watch; an engine's never
            // does.
            let Some(app) = self.app.upgrade() else {
                return;
            };
            let config = app.config();
            self.tend_ptp(&app, &config);
            self.tend_nmos(&app, &config);
        }
    }

    fn tend_ptp(&mut self, app: &Arc<App>, config: &Config) {
        let Some(name) = ptp_link(config) else {
            self.ptp = PtpWatch::started(true);
            return;
        };
        let status = app.node_service().ptp().status();
        let up = (self.looker)(&name).up();
        let who = self.who;
        match self
            .ptp
            .step(up, status.running, status.hears_master, Instant::now())
        {
            PtpAction::Nothing => {}
            PtpAction::Start => {
                let status = app.apply_ptp_settings(config);
                match (status.running, status.note) {
                    (true, _) => lunalux_log::say!(
                        "{who}: {name} has its address — ptp following domain {} on {name}",
                        status.domain
                    ),
                    (false, Some(note)) => lunalux_log::say!("{who}: ptp not running — {note}"),
                    (false, None) => lunalux_log::say!("{who}: ptp not running."),
                }
            }
            PtpAction::Restart => {
                lunalux_log::say!(
                    "{who}: ptp heard no grandmaster in the {} s since {name} came back — \
                     starting it again",
                    PTP_GRACE.as_secs()
                );
                app.stop_ptp();
                let status = app.apply_ptp_settings(config);
                if let (false, Some(note)) = (status.running, status.note) {
                    lunalux_log::say!("{who}: ptp not running — {note}");
                }
            }
        }
    }

    fn tend_nmos(&mut self, app: &Arc<App>, config: &Config) {
        let name = config.node_interface();
        let now = name.as_deref().map(|name| (self.looker)(name));
        let who = self.who;

        if let Some(then) = self.then.take() {
            // Waiting: start the moment the link has an address — or at
            // once if the operator has since cleared it, so the node says
            // why it is not running instead of waiting for nothing.
            if let (Some(name), Some(look)) = (&name, now) {
                if !look.addressed() {
                    app.set_waiting_for(Some(name.clone()));
                    self.then = Some(then);
                    return;
                }
            }
            app.address_node(config);
            let nmos = bring_up_nmos(app, config, self.registry_port);
            if let (Some(name), Some(address)) = (&name, now.and_then(|look| look.address)) {
                lunalux_log::say!("{who}: {name} has its address ({address}) — starting the node");
            }
            for note in &nmos.notes {
                lunalux_log::say!("{who}: {note}");
            }
            app.hold_network(nmos);
            app.set_waiting_for(None);
            then(app);
            self.link = now;
            return;
        }

        // Up: say when the link drops and comes back, for the journal.
        let (Some(name), Some(look)) = (name, now) else {
            self.link = None;
            return;
        };
        if let Some(was) = self.link {
            match (was.up(), look.up()) {
                (true, false) => lunalux_log::say!("{who}: {name} is down"),
                (false, true) => match app.stale_address_note() {
                    // R-24's rule: a node does not move to a new address.
                    Some(note) => lunalux_log::say!("{who}: {name} is back. {note}"),
                    None => lunalux_log::say!(
                        "{who}: {name} is back at {}",
                        look.address.map_or("?".to_string(), |a| a.to_string())
                    ),
                },
                _ => {}
            }
        }
        self.link = Some(look);
    }
}

/// What the card watcher does about PTP on one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PtpAction {
    Nothing,
    /// Not running, and its link is up: start it.
    Start,
    /// Running, but deaf since its link came back: start it afresh.
    Restart,
}

/// PTP's link as the watcher last saw it.
#[derive(Debug, Clone, Copy)]
struct PtpWatch {
    /// The link was up at the last look; `None` before the first.
    up: Option<bool>,
    /// A start has been tried since the link was last up, so a clock that
    /// fails for some other reason is not tried on every tick.
    tried: bool,
    /// When the link came back, while PTP has not yet heard its
    /// grandmaster since.
    back_at: Option<Instant>,
}

impl PtpWatch {
    /// After the start-up's own attempt: `tried` says whether it had an
    /// address to try on.
    fn started(tried: bool) -> PtpWatch {
        PtpWatch {
            up: None,
            tried,
            back_at: None,
        }
    }

    fn step(&mut self, up: bool, running: bool, hears_master: bool, now: Instant) -> PtpAction {
        let was = self.up.replace(up);
        if !up {
            self.tried = false;
            self.back_at = None;
            return PtpAction::Nothing;
        }
        if !running {
            self.back_at = None;
            if self.tried {
                return PtpAction::Nothing;
            }
            self.tried = true;
            return PtpAction::Start;
        }
        self.tried = true;
        if was == Some(false) {
            self.back_at = Some(now);
        }
        match self.back_at {
            Some(_) if hears_master => {
                self.back_at = None;
                PtpAction::Nothing
            }
            Some(at) if now.duration_since(at) >= PTP_GRACE => {
                self.back_at = None;
                PtpAction::Restart
            }
            _ => PtpAction::Nothing,
        }
    }
}

/// Opens this launch's run log if the settings say to (L-01), and returns
/// the sentence to print about it.
///
/// Here rather than in either `main` for exactly the reason this module
/// exists: a second entry point is a second product, and a `.app` that
/// silently ignored the switch an operator set on the page would be the
/// M6-shaped failure again in a new place. `None` means logging is off,
/// which is the shipped default and worth no sentence at all.
pub fn open_run_log(config: &Config, settings_path: &std::path::Path) -> Option<String> {
    if !config.bench_logging(None) {
        return None;
    }
    Some(match crate::runlog::start(config, settings_path) {
        Ok(path) => format!("logging this run to {}", path.display()),
        // Never fatal, for the same reason nothing in this module is: a
        // bench that could not write its diagnostics is still a
        // measurement tool, and the operator is told rather than left to
        // find an empty folder later.
        Err(message) => format!("not logging this run — {message}"),
    })
}

/// Brings this machine's PTP clock up, if the settings ask for it
/// (ADR 0030).
///
/// Here rather than in either `main` for this module's founding reason: a
/// second entry point is a second product, and a `.app` that quietly
/// ignored the PTP switch an operator set on the page would be the
/// M6-shaped failure again in a new place.
///
/// **Arming is what makes the supervisor real.** Until this runs, the
/// supervisor in the node service records settings and starts nothing —
/// which is what keeps `cargo test` from ever opening a PTP socket on a
/// developer's machine, however a test's configuration is spelled.
///
/// Never fatal. A machine whose clock will not lock is still a
/// measurement tool; what it must not do is say nothing about it.
pub fn bring_up_ptp(app: &Arc<App>, config: &Config) -> Vec<String> {
    let supervisor = app.node_service();
    let supervisor = supervisor.ptp();
    supervisor.arm();
    let status = app.apply_ptp_settings(config);

    let mut notes = Vec::new();
    if !status.enabled {
        // The shipped state, and not worth a sentence: a machine that
        // follows no clock is the peer-to-peer floor this project started
        // from, not a degradation.
        return notes;
    }
    match (status.running, &status.note) {
        (true, _) => notes.push(format!(
            "ptp following domain {} on {} — the whole machine sends on this clock",
            status.domain,
            status.interface.as_deref().unwrap_or("?")
        )),
        (false, Some(note)) => notes.push(format!("ptp not running — {note}")),
        (false, None) => notes.push("ptp not running.".to_string()),
    }
    notes
}

/// Clears anything a *previous* Bench left running on this machine, and
/// says what it found — the first thing a launch does, before it starts a
/// viewer or a sender of its own.
///
/// R-35's fourth criterion. The owner's shrimpbrat session found a
/// `viewer-dev` from an earlier Bench still alive at 79% of a core, still
/// joined to three multicast groups, receiving every stream a second time
/// through the one adapter — and invisible everywhere except `/api/v1/ps`,
/// because the slot on the page was showing the *new* viewer. The cost was
/// measured on the sender: 2,165,532 late packets that stopped
/// accumulating the instant the ghost was killed. Inheriting one of those
/// silently is P-01's contamination all over again, and no operator is
/// going to think to hunt for a ghost by pid.
///
/// What is stopped is only what can be proved — see
/// [`crate::procs::leftovers`]: a LunaLux process orphaned onto launchd
/// that carries the `--watch-parent <pid>` flag Bench puts on everything
/// it launches, for a Bench that is no longer running. Anything else
/// orphaned is *named and left alone*, because a viewer started by hand is
/// orphaned in exactly the same way and is somebody's deliberate window.
/// The LunaLux Viewer application itself (V-06) is not even named: it is
/// an app the operator opened, like Bench's own.
///
/// Never fatal, like everything else here: a machine whose `ps` cannot be
/// read is still a bench.
pub fn clear_leftovers() -> Vec<String> {
    let processes = match crate::procs::snapshot(&[]) {
        Ok(processes) => processes,
        // Not worth a sentence to an operator: the process panel says the
        // same thing, at more length, on a page they can act from.
        Err(_) => return Vec::new(),
    };
    let me = std::process::id();
    let (stale, unproven) = crate::procs::leftovers(&processes, me, &crate::procs::is_running);

    let mut notes = Vec::new();
    for process in stale {
        let what = format!(
            "{} (pid {}, running {}) was left behind by a LunaLux that is no longer here",
            process.name, process.pid, process.runtime
        );
        notes.push(match crate::procs::stop(process.pid) {
            Ok(said) => format!("{what} — stopped it: {said}"),
            Err(problem) => format!("{what}, and could not be stopped: {problem}"),
        });
    }
    for process in unproven {
        // Said, never signalled: this is not provably ours (P-03).
        notes.push(format!(
            "{} (pid {}) has been running {} with no parent watching it. LunaLux did not start              it, so it has been left alone — stop it from the process panel if it should not be              there.",
            process.name, process.pid, process.runtime
        ));
    }

    if lunalux_log::is_on() && !notes.is_empty() {
        lunalux_log::event("leftover_processes")
            .message(notes.join(" "))
            .field("count", notes.len())
            .emit();
    }
    notes
}

/// Puts this machine's node on a registry, and keeps it there (N-04).
///
/// Three situations, all of them normal (ADR 0021): an operator has typed
/// a registry into `[registry]`, which wins outright; nobody has, so the
/// NMOS link is browsed for one; or there is no registry anywhere, which
/// is the peer-to-peer path this project started from and needs no
/// sentence at all — the node is already advertised and already findable.
///
/// Never fatal, like everything else here. The only failure this can
/// report is the machine having no DNS-SD to browse with, which costs the
/// *discovered* half and leaves a typed registry working.
fn join_a_registry(
    app: &Arc<App>,
    config: &Config,
    interface: lunalux_nmos::dnssd::InterfaceIndex,
) -> Vec<String> {
    let manual = config
        .registry
        .address
        .as_deref()
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(|address| RegistryAddress::typed(address, config.registry.port));

    let registrar = Registrar::start(
        RegistrarConfig {
            manual,
            interface: Some(interface),
        },
        {
            // The node's own API is what gets registered, so a registry's
            // copy of this machine and a controller's direct read of it
            // cannot disagree (`crate::node::resource_set`). Re-read every
            // tick, which is how a sender starting or an OBS source
            // arriving reaches the registry without anything having to
            // announce it.
            let node = Arc::clone(&app.node());
            move || crate::node::resource_set(&node)
        },
    );

    match registrar {
        Ok(registrar) => {
            app.spawn_registrar(registrar);
            Vec::new()
        }
        Err(error) => vec![format!(
            "this machine is not looking for an NMOS registry: {error} — {}",
            error.what_to_do()
        )],
    }
}

/// Serves this machine's node on the NMOS link, advertises it there if the
/// network can reach it, looks for other nodes on the same link, and hosts
/// this machine's registry if it is set to.
///
/// `registry_port` is the command line's stateless override
/// (`--registry-port`). With none given, `[registry] serve` decides and
/// `serve_port` says where — which is what makes the double-clicked `.app`
/// able to host one at all (ADR 0023).
///
/// Nothing here is fatal to the *bench* — a port already taken, or a link
/// that cannot be advertised on, costs the NMOS features and leaves the
/// measurement tool working. What is deliberately fatal to the **node** is
/// having no NMOS link at all: ADR 0020 §3 rules that a node which does
/// not come up beats one that announces itself, its API endpoint and its
/// resource list on every network this machine happens to be attached to.
/// So there is no fallback here, only a sentence.
pub fn bring_up_nmos(app: &Arc<App>, config: &Config, registry_port: Option<u16>) -> Nmos {
    let mut notes = Vec::new();
    // N-12: this machine's walls and Viewer, and every other engine found.
    // Started whether or not NMOS comes up: the walls are this machine's
    // own, and the page lists them either way.
    app.spawn_machines();

    let link = match crate::node::nmos_link(config) {
        Ok(link) => link,
        Err(message) => {
            // Not looking, either: browsing narrows with advertising, and
            // a machine that is announcing nothing has no network it could
            // route video over anyway.
            app.spawn_discovery(NodeDirectory::not_looking(message.clone()));
            notes.push(message);
            return Nmos {
                serving: false,
                address: None,
                advertisement: None,
                registry: None,
                registry_address: None,
                registry_advertisement: None,
                notes,
            };
        }
    };

    // One interface, chosen. Not `0.0.0.0`: narrowing the announcement
    // while the service answers everywhere only hides the door, and IS-05
    // is an unauthenticated PATCH that starts and stops senders.
    let node_addr = SocketAddr::new(IpAddr::V4(link.address), config.node.port);
    let serving = match crate::node::serve(app.node(), node_addr, {
        // ADR 0018: routing a stream to one of this machine's receivers is
        // what opens a viewer window for it. M6-07: switching on one of its
        // senders is what starts the pattern generator.
        let receiving = Arc::clone(app);
        let sending = Arc::clone(app);
        crate::node::Actions::receivers(Arc::new(move |change| {
            receiving.apply_receiver_change(change)
        }))
        .with_senders(Arc::new(move |change, by| {
            sending.apply_sender_change_from(change, by)
        }))
    }) {
        Ok(()) => true,
        Err(message) => {
            notes.push(message);
            false
        }
    };

    let host = link.address.to_string();
    let advertisable = crate::advertise::is_reachable_from_the_network(&host);
    if serving && !advertisable {
        // Not an error, and said as such: loopback is how every
        // self-contained check on this bench runs (M6-04).
        notes.push(crate::advertise::LOOPBACK_NOT_ADVERTISED.to_string());
    }
    let advertisement = (serving && advertisable)
        .then(|| {
            Advertisement::start(app.node(), &config.node_label(&host), link.index)
                .map(Arc::new)
                .map_err(|error| {
                    notes.push(format!(
                        "this machine's node is not being advertised: {error} — {}",
                        error.what_to_do()
                    ));
                })
                .ok()
        })
        .flatten();

    // N-12: the door — the page's own routes on the NMOS link's address,
    // for another machine's Settings presenting the site token. Only where
    // the node is announced: its `services` is how the others find it.
    if serving && advertisable {
        let door = SocketAddr::new(IpAddr::V4(link.address), config.bench.port);
        match crate::server::open_network_door(Arc::clone(app), door) {
            Ok(()) if config.bench.site_token.is_empty() => notes.push(format!(
                "other machines' Settings may open this one at http://{door}/ once a site token \
                 is set"
            )),
            Ok(()) => notes.push(format!(
                "other machines' Settings open this one at http://{door}/ with the site token"
            )),
            Err(message) => notes.push(format!(
                "other machines cannot open this one's Settings: {message}"
            )),
        }
    }

    // The same interface it is advertised on: a node found somewhere this
    // machine's node is not announced is a node video could not be routed
    // to (ADR 0020).
    app.spawn_discovery(NodeDirectory::start(advertisement.clone(), link.index));

    // …and on the same interface again, look for a registry to join
    // (N-04, ADR 0021). Only when the node is actually serving: a registry
    // entry pointing at an API that is not answering is worse than no
    // entry at all, because a controller will offer to route to it.
    if serving {
        notes.extend(join_a_registry(app, config, link.index));
    }

    // Every one of these means "this node's resources may come back with
    // different ids next time", which is exactly the sort of thing that is
    // invisible until a controller's routing mysteriously stops working.
    notes.extend(app.node().identity_warnings());

    // L-01 asks for "NMOS node up/down". This is the moment it is decided
    // for the life of the process, and the answer is three separate facts
    // an operator conflates: serving the API, being advertised, and being
    // findable. R-30 made the difference between them matter.
    if lunalux_log::is_on() {
        lunalux_log::event("nmos_node")
            .about(&host)
            .message(if serving {
                format!("this machine's node is serving on {node_addr}")
            } else {
                "this machine's node is not serving".to_string()
            })
            .field("serving", serving)
            .field("address", serving.then(|| node_addr.to_string()))
            .field("advertised", advertisement.is_some())
            .field("interface", link.name.clone())
            .field("notes", notes.join(" "))
            .emit();
    }

    // ADR 0021 situation 2, and only when something asked: a registry
    // nobody asked for is a second registry on a plant that already has
    // one. Who may ask is ADR 0023 — the saved setting, or the flag that
    // overrides it — and `serve_on` is the one place that decides between
    // them, so the two entry points cannot answer it differently.
    let (registry, registry_address, registry_advertisement) = config
        .registry
        .serve_on(registry_port)
        .map(|port| bring_up_registry(config, &link, port, advertisable, &mut notes))
        .unwrap_or_default();
    // Told to the `App` rather than only printed, because the page has to
    // say it too: a machine hosting the registry and a machine that merely
    // found one look identical in every other field.
    app.set_hosted_registry(registry_address);

    Nmos {
        serving,
        address: serving.then_some(node_addr),
        advertisement,
        registry,
        registry_address,
        registry_advertisement,
        notes,
    }
}

/// Starts this machine's registry on the NMOS link, and advertises it
/// there if the network can reach it.
///
/// Same shape as the node above it and for the same reasons: one named
/// interface, never `0.0.0.0`, and a loopback machine serves but does not
/// announce. Nothing here is fatal — a bench whose registry could not
/// start is still a bench, and a plant whose registry did not start needs
/// to be told in a sentence rather than left to wonder.
#[allow(clippy::type_complexity)]
fn bring_up_registry(
    config: &Config,
    link: &crate::node::NmosLink,
    port: u16,
    advertisable: bool,
    notes: &mut Vec<String>,
) -> (
    Option<Arc<lunalux_nmos_registry::Registry>>,
    Option<SocketAddr>,
    Option<Arc<crate::registry::Advertisement>>,
) {
    let host = link.address.to_string();
    let registry = Arc::new(lunalux_nmos_registry::Registry::new(
        lunalux_nmos_registry::RegistryConfig {
            // Two Macs on one plant must not both be "LunaLux Registry",
            // for exactly the reason two nodes must not both be "LunaLux".
            label: format!("{} registry", config.node_label(&host)),
            ..lunalux_nmos_registry::RegistryConfig::default()
        },
    ));
    let address = match crate::registry::serve(
        Arc::clone(&registry),
        SocketAddr::new(IpAddr::V4(link.address), port),
    ) {
        Ok(address) => address,
        Err(message) => {
            notes.push(message);
            return (None, None, None);
        }
    };
    notes.push(format!(
        "this machine is hosting an NMOS registry on {address} — nodes with no registry          configured will find it by DNS-SD"
    ));

    let advertisement = advertisable
        .then(|| {
            crate::registry::Advertisement::start(&registry, address.port(), link.index)
                .map(Arc::new)
                .map_err(|error| {
                    notes.push(format!(
                        "this machine's registry is not being advertised: {error} — {}",
                        error.what_to_do()
                    ));
                })
                .ok()
        })
        .flatten();
    if !advertisable {
        notes.push(
            "This machine is set up for loopback, so its registry is not announcing itself to \
             the network. Nodes on other machines cannot find it until the NMOS link names a \
             real interface."
                .to_string(),
        );
    }

    if lunalux_log::is_on() {
        lunalux_log::event("nmos_registry")
            .about(&host)
            .message(format!("this machine's registry is serving on {address}"))
            .field("address", address.to_string())
            .field("advertised", advertisement.is_some())
            .field("interface", link.name.clone())
            .emit();
    }

    (Some(registry), Some(address), advertisement)
}

/// The signals that end an engine from outside: `SIGTERM` (`systemctl
/// stop`, a package upgrade or removal, `launchctl`, the Mac uninstaller),
/// `SIGINT` (Ctrl-C in a terminal) and `SIGHUP` (the terminal closing).
#[cfg(unix)]
const TERMINATION: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

#[cfg(unix)]
fn termination_set() -> libc::sigset_t {
    // SAFETY: `sigemptyset` initialises the set it is handed, and
    // `sigaddset` only writes into that initialised set.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in TERMINATION {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

/// Holds the termination signals for [`quit_cleanly_on_termination`] to
/// take (R-43). Call it first in `main`, while the process is still one
/// thread: every thread started afterwards inherits the mask, so none of
/// them can be the one a signal kills the process through.
///
/// **Children inherit it too.** A signal mask survives `exec`, and
/// `std::process::Command` does not clear it (measured on macOS and on
/// the-brain, N-19). Every process this engine starts for the long term
/// goes through [`release_held_signals`], or it cannot be stopped by
/// anything but SIGKILL — MV-20's five-hour pattern.
pub fn hold_termination_signals() {
    #[cfg(unix)]
    {
        let set = termination_set();
        // SAFETY: a valid, initialised set, and no previous mask wanted.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    }
}

/// Starts `command`'s process with the termination signals this engine
/// holds let through again (N-19), so it stops on `SIGTERM` like any
/// process started from a terminal.
///
/// Done between `fork` and `exec`, in the child only: releasing them on
/// the spawning thread would open a window in which a signal meant for
/// the engine's clean quit killed it instead.
pub fn release_held_signals(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let set = termination_set();
        // SAFETY: the closure runs in the child between `fork` and `exec`,
        // where only async-signal-safe calls are allowed; `sigprocmask` is
        // one, and it reads a set built before the fork.
        unsafe {
            command.pre_exec(move || {
                libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// Makes a termination signal a clean quit (R-43): a thread waits for one
/// of the signals [`hold_termination_signals`] held, then runs `on_quit`
/// and exits 0.
///
/// Before this, `systemctl stop` — every upgrade and every removal of the
/// .deb — killed the engine outright: it never left the NMOS registry, so
/// to every controller it looked like a crash, still listed and offering
/// routes until the registry's garbage collection caught up (LX-12).
/// `on_quit` is [`App::shut_down`] for an engine, the same thing
/// `/api/v1/shutdown` and the Mac app's Quit do. A signal that arrived before
/// this was called waits, pending, and is taken as soon as it is.
pub fn quit_cleanly_on_termination(who: &'static str, on_quit: impl FnOnce() + Send + 'static) {
    #[cfg(unix)]
    {
        let spawned = std::thread::Builder::new()
            .name("termination".into())
            .spawn(move || {
                let set = termination_set();
                let mut signal: libc::c_int = 0;
                // SAFETY: a valid set and a valid out-pointer; `sigwait`
                // only fails on an invalid set, and then waits again.
                while unsafe { libc::sigwait(&set, &mut signal) } != 0 {}
                let name = match signal {
                    libc::SIGTERM => "SIGTERM",
                    libc::SIGINT => "SIGINT",
                    _ => "SIGHUP",
                };
                lunalux_log::say!(
                    "{who}: {name} — leaving the NMOS registry and stopping the clock, then quitting"
                );
                on_quit();
                std::process::exit(0);
            });
        if let Err(e) = spawned {
            lunalux_log::say!("{who}: no thread to quit cleanly on SIGTERM ({e})");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (who, on_quit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_config::Config;
    use lunalux_ports::free_port;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-startup-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("a temp directory");
        dir.join("config.toml")
    }

    /// R-30's acceptance criterion, end to end through the function both
    /// entry points call: an NMOS link that is not on this machine means
    /// **nothing comes up** — no server on any address, no advertisement,
    /// and no browse — and the reason is a sentence with the interface's
    /// name in it.
    ///
    /// The thing being pinned here is the absence of a fallback. The old
    /// shape bound `0.0.0.0` and advertised on every interface the daemon
    /// had, which on a one-NIC bench is indistinguishable from correct and
    /// on a laptop is this machine's identity and an unauthenticated IS-05
    /// PATCH endpoint offered to the office Wi-Fi.
    #[test]
    fn a_node_whose_interface_is_gone_does_not_come_up_anywhere() {
        let path = scratch("no-such-link");
        let mut config = Config::default();
        config.node.interface = Some("en99-not-here".into());
        let app = App::new(config.clone(), path.clone());

        let nmos = bring_up_nmos(&app, &config, None);
        assert!(!nmos.serving, "a node with no link must not serve");
        assert_eq!(
            nmos.address, None,
            "there is no address to serve on, and 0.0.0.0 is not a fallback"
        );
        assert!(nmos.advertisement.is_none(), "nor anything to announce");

        let said = nmos.notes.join(" ");
        assert!(said.contains("en99-not-here"), "{said}");
        assert!(said.contains("will not fall back"), "{said}");

        // Browsing narrows with advertising, and the panel is told why
        // rather than shown an empty list that reads as "nothing is out
        // there" (R-24's lesson, pointed at R-30's failure).
        let directory = app.discovered();
        assert!(!directory.running, "a machine with no link is not looking");
        let message = directory.message.expect("the panel is told why");
        assert!(message.contains("en99-not-here"), "{message}");

        std::fs::remove_file(&path).ok();
    }

    /// A machine that hosts a registry answers on it — with **no command
    /// line anywhere**, which is the whole of N-06 and the gap ADR 0023
    /// was raised to close.
    ///
    /// The `.app` entry point has no flag to pass and never will; what it
    /// has is this function and the settings file. So this drives the
    /// function the way the `.app` does — `registry_port: None` — and asks
    /// the registry's own APIs, rather than asserting that a field was set.
    #[test]
    fn a_saved_setting_hosts_a_registry_with_no_flag_anywhere() {
        let Some(real) = lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.is_usable_for_multicast() && i.primary_ipv4().is_some())
        else {
            eprintln!("skipped: this machine has no usable interface to resolve");
            return;
        };

        let path = scratch("serve-from-settings");
        let mut config = Config::default();
        config.node.interface = Some(real.name.clone());
        config.bench.results = path.parent().unwrap().join("results");
        config.registry.serve = true;
        config.registry.serve_port = free_port();
        // The node's own port has to be free too, and the default may be
        // taken by a Bench somebody is running.
        config.node.port = free_port();

        let app = App::new(config.clone(), path.clone());
        // `None` is what `app_macos.rs` passes, because a double click has
        // no command line to carry a flag on.
        let nmos = bring_up_nmos(&app, &config, None);

        let address = nmos
            .registry_address
            .unwrap_or_else(|| panic!("no registry came up: {}", nmos.notes.join(" ")));
        assert_eq!(address.port(), config.registry.serve_port);
        assert_eq!(
            app.hosted_registry(),
            Some(address),
            "and the page is told, so an operator does not have to infer it"
        );

        // The three surfaces N-05 built, asked as a controller and a
        // browser ask them.
        let registry = nmos.registry.expect("a hosted registry");
        let host = address.to_string();
        for (path, what) in [
            ("/x-nmos/registration/v1.3", "the registration API"),
            ("/x-nmos/query/v1.3/nodes", "the query API"),
            ("/", "the browser view"),
        ] {
            let answer = registry.respond(&lunalux_nmos_registry::ApiRequest {
                method: "GET",
                url: path,
                body: None,
                host: &host,
            });
            assert!(
                (200..300).contains(&answer.status),
                "{what} answered {} — {}",
                answer.status,
                answer.body
            );
        }

        std::fs::remove_file(&path).ok();
    }

    /// The off-by-default of ADR 0023, which is the decision rather than a
    /// convenience: a bench that started a registry by itself would put a
    /// second one on every plant that already has one.
    #[test]
    fn no_setting_and_no_flag_hosts_nothing() {
        let Some(real) = lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.is_usable_for_multicast() && i.primary_ipv4().is_some())
        else {
            eprintln!("skipped: this machine has no usable interface to resolve");
            return;
        };

        let path = scratch("serve-off-by-default");
        let mut config = Config::default();
        config.node.interface = Some(real.name.clone());
        config.bench.results = path.parent().unwrap().join("results");
        config.node.port = free_port();
        assert!(!config.registry.serve, "the default is off");

        let app = App::new(config.clone(), path.clone());
        let nmos = bring_up_nmos(&app, &config, None);
        assert!(nmos.registry.is_none(), "nothing asked for a registry");
        assert!(nmos.registry_address.is_none());
        assert_eq!(app.hosted_registry(), None);

        std::fs::remove_file(&path).ok();
    }

    /// Flag beats file, by name. A flag is something somebody typed just
    /// now; the file is what the machine was left set to.
    #[test]
    fn the_flag_beats_the_saved_setting() {
        let Some(real) = lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.is_usable_for_multicast() && i.primary_ipv4().is_some())
        else {
            eprintln!("skipped: this machine has no usable interface to resolve");
            return;
        };

        let path = scratch("flag-beats-file");
        let mut config = Config::default();
        config.node.interface = Some(real.name.clone());
        config.bench.results = path.parent().unwrap().join("results");
        config.node.port = free_port();
        config.registry.serve = true;
        config.registry.serve_port = free_port();
        let flag = free_port();

        let app = App::new(config.clone(), path.clone());
        let nmos = bring_up_nmos(&app, &config, Some(flag));
        let address = nmos
            .registry_address
            .unwrap_or_else(|| panic!("no registry came up: {}", nmos.notes.join(" ")));
        assert_eq!(
            address.port(),
            flag,
            "the flag decides where, not the saved port"
        );

        std::fs::remove_file(&path).ok();
    }

    /// R-33's reproduction, end to end: the owner's exact sequence, driven
    /// through the same function both entry points call. A launch with a
    /// link that cannot resolve, fixed by a Settings save while the
    /// process keeps running — ADR 0018 means the node does not follow
    /// that save, and every surface that says "not running" has to name
    /// the restart rather than leaving an operator to guess it the way the
    /// M4 machine did on 2026-09-01.
    #[test]
    fn settings_fixed_after_a_broken_launch_names_the_restart_on_every_surface() {
        let Some(real) = lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.is_usable_for_multicast() && i.primary_ipv4().is_some())
        else {
            eprintln!("skipped: this machine has no usable interface to resolve");
            return;
        };

        let path = scratch("settings-fixed-after-broken-launch");
        let dir = path.parent().unwrap().to_path_buf();

        let mut broken = Config::default();
        broken.node.interface = Some("en99-not-here".into());
        broken.bench.results = dir.join("results");
        let app = App::new(broken.clone(), path.clone());
        let nmos = bring_up_nmos(&app, &broken, None);
        assert!(
            !nmos.serving,
            "starts broken, exactly like the owner's machine"
        );
        assert!(
            app.nmos_restart_note().is_none(),
            "the settings as saved still would not let it run"
        );

        // The operator's fix: point the NMOS link at a real interface and
        // save, without restarting — R-28/R-30 already accept this write.
        let mut fixed = broken.clone();
        fixed.node.interface = Some(real.name.clone());
        app.save_settings(fixed)
            .expect("a real interface saves cleanly");

        let expected = format!(
            "The configuration changed since launch. Quit and reopen LunaLux to start the node \
             on {}.",
            real.name
        );

        // Settings: the one sentence, next to the dropdown that changed.
        assert_eq!(app.nmos_restart_note().as_deref(), Some(expected.as_str()));

        // The NMOS page (Connections panel): self_note carries it, and the
        // stale reason discovery started with is not shown alongside it —
        // R-28's own architect review flagged exactly this shape of
        // contradiction the other way round.
        let routing = app.routing();
        assert_eq!(routing.self_note.as_deref(), Some(expected.as_str()));
        assert_eq!(
            routing.message, None,
            "the frozen startup-time reason must not contradict self_note: {:?}",
            routing.message
        );

        // `/api/v1/status`'s `nodes` section — R-30's SESSION-NOTES calls it
        // "/api/v1/nodes" — carries the same sentence rather than the frozen
        // "en99-not-here" reason from before the fix.
        let directory = app.discovered();
        assert!(!directory.running, "the node still is not actually up");
        assert_eq!(directory.message.as_deref(), Some(expected.as_str()));

        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// This machine's loopback interface, which has an address everywhere
    /// the suite runs.
    fn loopback() -> lunalux_net::Interface {
        lunalux_net::list_interfaces()
            .expect("the interfaces")
            .into_iter()
            .find(|i| i.flags.is_loopback && i.primary_ipv4().is_some())
            .expect("a loopback interface with an address")
    }

    /// Whether something answers the Node API at `127.0.0.1:port`, and
    /// what it says its `self` is.
    fn node_self(port: u16) -> Option<serde_json::Value> {
        crate::network::request(
            "127.0.0.1",
            port,
            "GET",
            "/x-nmos/node/v1.3/self",
            None,
            None,
            &[],
            std::time::Duration::from_millis(300),
        )
        .ok()
        .filter(|reply| reply.status == 200)
        .and_then(|reply| reply.json())
    }

    /// Polls `answer` for up to `within`, and says how long it took.
    fn within<T>(
        within: std::time::Duration,
        mut answer: impl FnMut() -> Option<T>,
    ) -> Option<(T, std::time::Duration)> {
        let start = std::time::Instant::now();
        while start.elapsed() < within {
            if let Some(found) = answer() {
                return Some((found, start.elapsed()));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        None
    }

    /// LX-18's test without hardware: the engine starts while its NMOS
    /// link has no address — a stand-in says so for loopback's name — then
    /// the link gets one. Nothing listens while it waits, Settings says
    /// what it is waiting for, and the node and the registry listen within
    /// two seconds of the address, with no restart.
    #[test]
    fn an_engine_waits_for_its_card_and_starts_when_it_has_an_address() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let lo = loopback();
        let path = scratch("waits-for-its-card");
        let mut config = Config::default();
        config.node.interface = Some(lo.name.clone());
        config.bench.results = path.parent().unwrap().join("results");
        config.node.port = free_port();
        config.registry.serve = true;
        config.registry.serve_port = free_port();
        let app = App::new(config.clone(), path.clone());

        let addressed = Arc::new(AtomicBool::new(false));
        let looker: Looker = {
            let addressed = Arc::clone(&addressed);
            Arc::new(move |name| match addressed.load(Ordering::SeqCst) {
                true => look(name),
                false => Look {
                    exists: true,
                    address: None,
                    carrier: true,
                },
            })
        };
        let up = Arc::new(AtomicBool::new(false));
        let then: ThenUp = {
            let up = Arc::clone(&up);
            Box::new(move |_| up.store(true, Ordering::SeqCst))
        };
        let started = bring_up_network_with(&app, &config, None, "test", then, looker);

        assert_eq!(started.waiting_for.as_deref(), Some(lo.name.as_str()));
        assert_eq!(started.node_address, None);
        let said = started.notes.join(" ");
        assert!(said.contains(&format!("Waiting for {}", lo.name)), "{said}");
        let note = app
            .nmos_restart_note()
            .expect("Settings says it is waiting");
        assert!(
            note.contains("Waiting for") && !note.contains("Quit"),
            "{note}"
        );
        assert_eq!(app.routing().self_note.as_deref(), Some(note.as_str()));
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert!(node_self(config.node.port).is_none(), "nothing listens yet");
        assert!(!up.load(Ordering::SeqCst));

        addressed.store(true, Ordering::SeqCst);
        let (node, took) = within(std::time::Duration::from_secs(2), || {
            node_self(config.node.port)
        })
        .expect("the node answers within 2 s of the address");
        eprintln!("the node answered {took:?} after the address");
        assert_eq!(
            node["href"],
            format!("http://127.0.0.1:{}/", config.node.port)
        );
        let (registry, _) = within(std::time::Duration::from_secs(2), || app.hosted_registry())
            .expect("the registry is up too");
        assert!(std::net::TcpStream::connect(registry).is_ok());
        assert!(within(std::time::Duration::from_secs(1), || app
            .waiting_for()
            .is_none()
            .then_some(()))
        .is_some());
        assert_eq!(app.nmos_restart_note(), None);
        assert!(up.load(Ordering::SeqCst), "what waits for the node ran");

        std::fs::remove_file(&path).ok();
    }

    /// A node built while its link was not here — on `localhost` — takes
    /// the address the link has when it comes, before it is served: its
    /// `href` follows, and its name stays the machine's host name (N-28). Here the link arrives by the operator choosing one
    /// that is here, which the engine reads as it waits.
    #[test]
    fn a_node_built_before_its_link_had_an_address_takes_the_address_it_gets() {
        let lo = loopback();
        let path = scratch("takes-its-address");
        let mut config = Config::default();
        config.node.interface = Some("en99-not-here".into());
        config.bench.results = path.parent().unwrap().join("results");
        config.node.port = free_port();
        let app = App::new(config.clone(), path.clone());
        let host = lunalux_config::host_name();
        assert_eq!(
            app.machine_label(),
            host.clone().unwrap_or_else(|| "localhost".into())
        );

        let started = bring_up_network(&app, &config, None, "test", |_| {});
        assert_eq!(started.waiting_for.as_deref(), Some("en99-not-here"));
        let note = app.nmos_restart_note().unwrap();
        assert!(note.contains("not on this machine yet"), "{note}");

        let mut fixed = config.clone();
        fixed.node.interface = Some(lo.name.clone());
        app.save_settings(fixed).expect("loopback saves");

        let address = lo.primary_ipv4().unwrap();
        let (node, _) = within(std::time::Duration::from_secs(2), || {
            node_self(config.node.port)
        })
        .expect("the node answers within 2 s");
        assert_eq!(
            node["href"],
            format!("http://{address}:{}/", config.node.port)
        );
        let name = host.unwrap_or_else(|| address.to_string());
        assert_eq!(node["label"], name);
        assert_eq!(app.machine_label(), name);
        assert_eq!(app.stale_address_note(), None, "nothing out there is stale");

        std::fs::remove_file(&path).ok();
    }

    /// The PTP rule across a link that drops and returns: started when its
    /// link first has an address, not again on every tick if that fails,
    /// and started afresh only when it stays deaf for the grace after the
    /// link comes back.
    #[test]
    fn ptp_is_started_when_its_link_comes_and_again_if_it_comes_back_deaf() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);

        // Waiting at start-up: nothing until the address, then one start.
        let mut watch = PtpWatch::started(false);
        assert_eq!(watch.step(false, false, false, at(0)), PtpAction::Nothing);
        assert_eq!(watch.step(true, false, false, at(1)), PtpAction::Start);
        assert_eq!(watch.step(true, false, false, at(2)), PtpAction::Nothing);

        // Running, the link drops for a ring change and comes back, and
        // the follower hears its grandmaster again: left alone.
        let mut watch = PtpWatch::started(true);
        assert_eq!(watch.step(true, true, true, at(0)), PtpAction::Nothing);
        assert_eq!(watch.step(false, true, false, at(1)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, false, at(7)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, true, at(8)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, false, at(20)), PtpAction::Nothing);

        // …and deaf for the grace after it came back: started afresh, once.
        assert_eq!(watch.step(false, true, false, at(21)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, false, at(27)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, false, at(31)), PtpAction::Nothing);
        assert_eq!(watch.step(true, true, false, at(32)), PtpAction::Restart);
        assert_eq!(watch.step(true, true, false, at(40)), PtpAction::Nothing);

        // A failed start is tried again only after the link comes back.
        let mut watch = PtpWatch::started(true);
        assert_eq!(watch.step(true, false, false, at(0)), PtpAction::Nothing);
        assert_eq!(watch.step(false, false, false, at(1)), PtpAction::Nothing);
        assert_eq!(watch.step(true, false, false, at(2)), PtpAction::Start);
    }

    /// Both entry points must bring NMOS up, and the reason this is a test
    /// rather than a convention is that the convention failed: the `.app`
    /// shipped in v0.1.6 and v0.2.0 serving the page and nothing else,
    /// while every test and every session drove the CLI and saw a working
    /// node. A second entry point is a second product (R-19 taught the
    /// same lesson about the viewer); this asserts they agree.
    #[test]
    fn every_entry_point_brings_nmos_up() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("bring_up_network"),
                "{what} does not bring NMOS up, so everything M6 built is \
                 absent from it"
            );
        }
        // …through the one function that also waits for the card (LX-18),
        // and it brings both up.
        let this = include_str!("startup.rs");
        let body = &this[this.find("fn bring_up_network_with(").unwrap()..];
        let body = &body[..body.find("\nimpl Started").unwrap()];
        assert!(body.contains("bring_up_ptp(") && body.contains("bring_up_nmos("));
        // And both must reach the registry switch through it rather than
        // around it. The `.app` passes `None` because a double click has no
        // command line — that is the *flag*, not the setting, and the
        // setting is read inside `bring_up_nmos` (ADR 0023). A second
        // reading of the config here would be a second place for the two
        // entry points to disagree, which is what N-06 existed to end.
        assert!(
            !include_str!("bin/app_macos.rs").contains("registry_port"),
            "the .app has grown its own idea of registry hosting; there is one \
             decision and `RegistrySettings::serve_on` is where it lives"
        );
    }

    /// The same guard for the machine's clock, and for the same reason:
    /// an operator who turns PTP on from the page and then launches the
    /// `.app` tomorrow must get a locked clock, not a free-running one
    /// that quietly declares `localmac` to a converter which will then
    /// refuse their audio (ADR 0030 §2, and the 2026-09-20 bench day).
    #[test]
    fn every_entry_point_brings_the_clock_up() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("bring_up_network"),
                "{what} ignores the PTP switch, so an operator who turned the \
                 machine's clock on gets a free-running one"
            );
        }
    }

    /// R-43, the same guard for quitting: `systemctl stop`, an upgrade, a
    /// removal and the Mac uninstaller all send SIGTERM, and an entry point
    /// that does not take it drops off the network like a crash (LX-12).
    #[test]
    fn every_entry_point_quits_cleanly_on_a_termination_signal() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("hold_termination_signals")
                    && source.contains("quit_cleanly_on_termination"),
                "{what} dies on SIGTERM instead of leaving the registry first"
            );
        }
    }

    /// A machine that follows no clock says nothing about it: off is the
    /// shipped state and not a degradation, so it costs no sentence.
    #[test]
    fn a_machine_with_ptp_off_is_brought_up_silently() {
        let app = App::new(Config::default(), PathBuf::from("/tmp/lunalux-test.toml"));
        let notes = bring_up_ptp(&app, &Config::default());
        assert!(notes.is_empty(), "{notes:?}");
        let status = app.ptp_status();
        assert!(!status.enabled);
        assert!(!status.running);
        assert!(status.region.is_none(), "an off machine publishes no clock");
    }

    /// PTP on with nowhere to listen is a sentence, and still not fatal —
    /// a bench whose clock will not lock is still a measurement tool.
    #[test]
    fn a_clock_that_cannot_start_says_so_and_does_not_stop_the_bench() {
        let mut config = Config::default();
        config.ptp.enabled = true;
        config.network.interface = None;
        let app = App::new(config.clone(), PathBuf::from("/tmp/lunalux-test.toml"));
        let notes = bring_up_ptp(&app, &config);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("not running"), "{}", notes[0]);
        assert!(!app.ptp_status().running);
    }

    /// The same guard for L-01's switch, and for the same reason: an
    /// operator who turns logging on from the page and then launches the
    /// `.app` tomorrow must get a log, not silence.
    #[test]
    fn every_entry_point_opens_the_run_log() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("open_run_log"),
                "{what} ignores the run-log switch, so an operator who turned \
                 logging on gets nothing from it"
            );
        }
    }

    /// The third thing both entry points must do, guarded for the reason
    /// the two above are: a leftover viewer costs every measurement taken
    /// while it lives (R-35), and a `.app` that swept for them while the
    /// CLI did not — or the other way round — would be the R-23 failure
    /// again in a third place.
    #[test]
    fn every_entry_point_clears_what_a_previous_bench_left_running() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("clear_leftovers"),
                "{what} starts without sweeping for a previous Bench's orphans, so it can                  inherit one and measure through it"
            );
        }
    }

    /// It is safe to run on a machine with nothing to clear — which is
    /// every machine this suite runs on — and says nothing when there is
    /// nothing to say.
    ///
    /// This really does shell out to `ps` and read this machine's own
    /// process table. What it must never do is stop anything: the only
    /// candidates are processes orphaned onto launchd carrying a
    /// `--watch-parent` for a dead pid, and a test runner's own children
    /// are neither.
    #[test]
    fn a_machine_with_nothing_left_over_is_swept_in_silence() {
        for note in clear_leftovers() {
            assert!(
                !note.contains("stopped it"),
                "the sweep stopped something on a machine running the test suite: {note}"
            );
        }
    }

    #[test]
    fn logging_off_opens_nothing_and_says_nothing() {
        let config = Config::default();
        assert!(!config.bench_logging(None), "logging must ship off");
        assert_eq!(
            open_run_log(&config, std::path::Path::new("/nowhere")),
            None
        );
        assert!(!lunalux_log::is_on());
    }

    /// N-19: a child this engine starts can be stopped with `SIGTERM`,
    /// though the engine holds it. The child is `sleep`, which never
    /// touches its own mask — unlike a shell: Linux's `dash` clears it at
    /// startup, which would pass the control below for the wrong reason.
    #[cfg(unix)]
    #[test]
    fn a_child_is_started_with_the_held_signals_released() {
        use std::os::unix::process::ExitStatusExt;
        let stopped_by_term = |release: bool| {
            let mut command = std::process::Command::new("sleep");
            command.arg("5");
            if release {
                release_held_signals(&mut command);
            }
            // Held on this thread only, as the engine holds them on every
            // thread, and put back after.
            let set = termination_set();
            let mut before: libc::sigset_t = unsafe { std::mem::zeroed() };
            // SAFETY: valid sets; this changes only the calling thread.
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut before) };
            let spawned = command.spawn();
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut()) };
            let mut child = spawned.expect("run sleep");
            // SAFETY: a signal to a child this test started.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            let asked = std::time::Instant::now();
            while asked.elapsed() < std::time::Duration::from_secs(1) {
                if let Some(status) = child.try_wait().expect("waitable") {
                    return status.signal() == Some(libc::SIGTERM);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            false
        };
        assert!(
            stopped_by_term(true),
            "a child the engine started could not be stopped with SIGTERM"
        );
        // The control: without it the child inherits the held signal and
        // keeps running (MV-20).
        assert!(
            !stopped_by_term(false),
            "an inherited mask no longer holds the signal, so the assertion above proves nothing"
        );
    }
}
