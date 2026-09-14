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

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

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

/// Clears anything a *previous* Bench left running on this machine, and
/// says what it found — the first thing a launch does, before it starts a
/// viewer or a sender of its own.
///
/// R-35's fourth criterion. The owner's shrimpbrat session found a
/// `viewer-dev` from an earlier Bench still alive at 79% of a core, still
/// joined to three multicast groups, receiving every stream a second time
/// through the one adapter — and invisible everywhere except `/api/ps`,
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
/// orphaned is *named and left alone*, because a `LunaLux Viewer.app`
/// double-clicked in the Finder is orphaned in exactly the same way and is
/// somebody's deliberate window.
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
            "{} (pid {}, running {}) was left behind by a LunaLux Bench that is no longer here",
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
/// network can reach it, and looks for other nodes on the same link.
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
        .with_senders(Arc::new(move |change| sending.apply_sender_change(change)))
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

    // ADR 0021 situation 2, and only on request: a registry nobody asked
    // for is a second registry on a plant that already has one.
    let (registry, registry_address, registry_advertisement) = registry_port
        .map(|port| bring_up_registry(config, &link, port, advertisable, &mut notes))
        .unwrap_or_default();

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

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_config::Config;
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
            "Settings changed since launch. Quit and reopen LunaLux Bench to start the node on \
             {}.",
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

        // `/api/status`'s `nodes` section — R-30's SESSION-NOTES calls it
        // "/api/nodes" — carries the same sentence rather than the frozen
        // "en99-not-here" reason from before the fix.
        let directory = app.discovered();
        assert!(!directory.running, "the node still is not actually up");
        assert_eq!(directory.message.as_deref(), Some(expected.as_str()));

        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).ok();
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
                source.contains("bring_up_nmos"),
                "{what} does not bring NMOS up, so everything M6 built is \
                 absent from it"
            );
        }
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
}
