//! LunaLux Bench — the binary. Everything it does lives in the library
//! next door (`lib.rs`); this reads the settings, applies whatever the
//! command line overrode, and starts the server.
//!
//! Every flag here is optional, and that is the point of R-01: the tool
//! starts on a machine it has never seen, writes down what it discovered,
//! and lets the operator correct it from the Settings panel rather than
//! from a command line. The flags remain because a tool must stay
//! scriptable — and because a flag is how a one-off run says "not this
//! machine's usual device" without editing anything.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lunalux_bench::app::App;
use lunalux_bench::procs::LinkState;
use lunalux_bench::server::serve;
use lunalux_config::Config;

/// LunaLux Bench: run the hardware bench from a browser.
#[derive(Parser)]
#[command(name = "lunalux-bench", version)]
struct Cli {
    /// Settings file to use instead of this machine's own
    /// (`~/Library/Application Support/LunaLux/config.toml` on macOS).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Control address (NMOS IS-04/IS-05) of a video device to drive.
    /// Optional — overrides the settings file for this run.
    #[arg(long)]
    device: Option<String>,

    /// Port the device's control address answers on.
    #[arg(long)]
    device_port: Option<u16>,

    /// Network interface the video arrives on, by kernel name.
    #[arg(long)]
    iface: Option<String>,

    /// Port to serve the page on.
    #[arg(long)]
    port: Option<u16>,

    /// Port to serve this machine's NMOS node on.
    #[arg(long)]
    node_port: Option<u16>,

    /// Host an NMOS registry on this machine, on this port — for a plant
    /// that has no registry of its own (ADR 0021). Overrides the
    /// `[registry] serve` setting, which is the saved way to ask for the
    /// same thing and the only way the app has (ADR 0023); this flag turns
    /// hosting on for one run and cannot turn it off. Off unless one of
    /// them asks: a second registry on a network that already has one is
    /// not a kindness. `8235` is the port most deployments expect.
    #[arg(long, value_name = "PORT")]
    registry_port: Option<u16>,

    /// Where to write results.
    #[arg(long, value_name = "DIR")]
    results: Option<PathBuf>,

    /// Print the page's address and exit — for checking the tool starts.
    #[arg(long)]
    check: bool,

    /// Print the settings this run would use, as the settings file spells
    /// them, and exit.
    #[arg(long)]
    print_settings: bool,

    /// List every LunaLux process on this machine and exit — the terminal
    /// form of the Settings page's process panel (P-03).
    #[arg(long)]
    ps: bool,

    /// Run as a headless machine (MV-14): no desktop, on purpose. The
    /// machine's walls are started here, headless, and kept up — each
    /// saved wall that starts with the machine, or wall 1 on a machine
    /// with none. What the systemd system service runs on a blade.
    #[arg(long)]
    headless: bool,
}

fn main() -> ExitCode {
    // First, while this process is still one thread: see the function.
    lunalux_nmos::dnssd::quiet_compat_warnings();
    // R-43: likewise one thread, so every thread after this one inherits
    // the mask; the waiter that uses it starts once there is an engine.
    lunalux_bench::startup::hold_termination_signals();

    let cli = Cli::parse();

    if cli.ps {
        return print_ps();
    }
    if cli.headless {
        lunalux_bench::launcher::declare_headless();
    }

    // The one tool that *creates* the settings file: it is the one an
    // operator opens on a machine that has never been configured, and the
    // Settings panel needs somewhere to save to.
    let loaded = match Config::open_or_create(cli.config.as_deref()) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("lunalux-bench: {e}");
            return ExitCode::FAILURE;
        }
    };
    for warning in &loaded.warnings {
        eprintln!("lunalux-bench: {} — {warning}", loaded.path.display());
    }
    let config = apply_flags(loaded.config, &cli);

    if cli.print_settings {
        print!("{}", config.to_toml());
        return ExitCode::SUCCESS;
    }

    if let Err(e) = std::fs::create_dir_all(&config.bench.results) {
        eprintln!(
            "lunalux-bench: cannot use {} for results: {e}",
            config.bench.results.display()
        );
        return ExitCode::FAILURE;
    }

    // Loopback only: no auth, no remote access (goal doc).
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.bench.port);
    if cli.check {
        println!("http://{addr}");
        return ExitCode::SUCCESS;
    }

    let path = loaded.path.clone();
    let app = App::new(config.clone(), path.clone());
    app.spawn_status_poller();
    // R-43: `systemctl stop` (an upgrade, a removal) and Ctrl-C quit the
    // way `/api/shutdown` does — off the registry, clock down.
    {
        let app = std::sync::Arc::clone(&app);
        lunalux_bench::startup::quit_cleanly_on_termination("lunalux-bench", move || {
            app.shut_down()
        });
    }

    // Both this binary and the .app bring NMOS up the same way, through
    // one function, because they did not once and the .app shipped without
    // any of it (R-23).
    // L-01: before NMOS, so the node coming up (or not) is inside the
    // file rather than a moment before it starts.
    if let Some(note) = lunalux_bench::startup::open_run_log(&config, &path) {
        eprintln!("lunalux-bench: {note}");
    }
    // R-35: before anything of this launch's own is started, so a viewer
    // left behind by a Bench that is gone cannot go on receiving into
    // every measurement this one takes.
    for note in lunalux_bench::startup::clear_leftovers() {
        lunalux_log::say!("lunalux-bench: {note}");
    }
    // The clock before NMOS, because a sender a controller can switch on
    // the moment the node appears should already have one (ADR 0030 §2:
    // the service locks and holds, so a sender starts instantly).
    for note in lunalux_bench::startup::bring_up_ptp(&app, &config) {
        lunalux_log::say!("lunalux-bench: {note}");
    }
    let nmos = lunalux_bench::startup::bring_up_nmos(&app, &config, cli.registry_port);
    for note in &nmos.notes {
        lunalux_log::say!("lunalux-bench: {note}");
    }
    let advertisement = nmos.advertisement.clone();
    // Held for the life of the process: dropping either withdraws the
    // service from DNS-SD.
    let registry_advertisement = nmos.registry_advertisement.clone();

    println!("LunaLux Bench");
    if loaded.created {
        println!(
            "  settings  {} (new — check them on the page)",
            path.display()
        );
    } else {
        println!("  settings  {}", path.display());
    }
    match config.device.endpoint() {
        Some(endpoint) => println!("  device    {endpoint}"),
        None => println!("  device    not set yet — name one in Settings"),
    }
    match config.interface(None) {
        Some(name) => println!("  interface {name}"),
        None => println!("  interface not set yet — choose one in Settings"),
    }
    println!("  results   {}", config.bench.results.display());
    if cli.headless {
        println!(
            "  headless  walls start with the machine, from {}",
            lunalux_bench::walls::walls_dir(&path).display()
        );
    }
    // Time is a machine-level fact now, so it is printed beside the other
    // machine-level facts rather than left to a log (ADR 0030 §8: making
    // PTP's state legible is product value, not decoration).
    let ptp = app.ptp_status();
    match (ptp.enabled, ptp.running) {
        (false, _) => println!("  ptp       off — streams will declare localmac"),
        (true, true) => println!(
            "  ptp       following domain {} on {}",
            ptp.domain,
            ptp.interface.as_deref().unwrap_or("?")
        ),
        (true, false) => println!(
            "  ptp       on, not running — {}",
            ptp.note.as_deref().unwrap_or("see the message above")
        ),
    }
    // The address, not just the port: which network this machine's node is
    // on is now a decision somebody made (ADR 0020), so it is worth
    // printing where anyone starting the tool will read it.
    match nmos.address {
        Some(node_addr) => match &advertisement {
            Some(advertisement) => println!(
                "  nmos node {node_addr} — advertised as \"{}\"",
                advertisement.advertised_name()
            ),
            None => println!("  nmos node {node_addr} (this machine, as an IS-04 node)"),
        },
        None => println!("  nmos node not serving — see the message above"),
    }
    if let Some(registry_addr) = nmos.registry_address {
        println!("  registry  {registry_addr} — this machine is hosting one (see it at http://{registry_addr}/)");
    }
    println!();
    println!("  open http://{addr}");
    println!();
    println!("{}", app.status().headline);

    // MV-14: after NMOS, so a wall's tiles and outputs register with a
    // node service that is already up.
    if cli.headless {
        if let Err(e) = app.keep_walls_up() {
            lunalux_log::say!("lunalux-bench: could not start the walls: {e}");
        }
    }

    let outcome = serve(app, addr);
    drop(registry_advertisement);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lunalux-bench: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `--ps`'s whole job: the same list `/api/ps` gives the page, read as a
/// table instead of JSON. Needs no settings file and starts nothing, so it
/// answers even while a real Bench on this machine is misbehaving.
fn print_ps() -> ExitCode {
    let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
    let processes = match lunalux_bench::procs::snapshot(&interfaces) {
        Ok(processes) => processes,
        Err(message) => {
            eprintln!("lunalux-bench: {message}");
            return ExitCode::FAILURE;
        }
    };
    if processes.is_empty() {
        println!("No LunaLux processes are running on this machine.");
        return ExitCode::SUCCESS;
    }
    println!(
        "{:<8} {:<20} {:<13} {:>7}  STARTED BY",
        "PID", "NAME", "RUNTIME", "CPU%"
    );
    for p in &processes {
        println!(
            "{:<8} {:<20} {:<13} {:>6.1}%  {}",
            p.pid, p.name, p.runtime, p.cpu_percent, p.started_by
        );
        if let Some(sender) = &p.sender {
            let link = match sender.link {
                LinkState::Carrier => "carrier ok",
                LinkState::NoCarrier => "NO CARRIER",
                // R-24: the adapter itself is gone, which is a louder
                // report than a cable being out — see `procs::LinkState`.
                LinkState::Gone => "INTERFACE GONE",
                LinkState::Unknown => "carrier unknown",
            };
            println!(
                "         sending to {} via {} ({link})",
                sender.destination,
                sender
                    .interface
                    .as_deref()
                    .unwrap_or("an unnamed interface"),
            );
        }
    }
    ExitCode::SUCCESS
}

/// Folds the command line into the settings, flag first.
///
/// The result is what the tool runs on *and* what the Settings panel
/// shows, which is deliberate: a panel displaying the file while the
/// process ran on something else would be the kind of quiet disagreement
/// this whole task exists to remove. Pressing Save writes what is on
/// screen, so a flag given for one run becomes permanent only if someone
/// looks at it and saves it.
fn apply_flags(mut config: Config, cli: &Cli) -> Config {
    let (address, port) = config.device_endpoint(cli.device.as_deref(), cli.device_port);
    config.device.address = address;
    config.device.port = port;
    config.network.interface = config.interface(cli.iface.as_deref());
    config.bench.port = config.bench_port(cli.port);
    config.node.port = config.node_port(cli.node_port);
    config.bench.results = config.results_dir(cli.results.as_deref());
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli() -> Cli {
        Cli {
            config: None,
            device: None,
            device_port: None,
            iface: None,
            port: None,
            node_port: None,
            registry_port: None,
            results: None,
            check: false,
            print_settings: false,
            ps: false,
            headless: false,
        }
    }

    #[test]
    fn a_flag_wins_and_everything_it_does_not_name_stays_as_the_file_had_it() {
        let mut file = Config::default();
        file.network.interface = Some("en7".into());
        file.device.address = "10.9.9.2".into();
        file.device.port = 8090;
        file.bench.port = 7810;
        file.bench.results = PathBuf::from("/tmp/results");

        let mut flags = cli();
        flags.device = Some("box.local".into());
        flags.port = Some(9000);

        let resolved = apply_flags(file, &flags);
        assert_eq!(resolved.device.address, "box.local");
        assert_eq!(
            resolved.device.port, 8090,
            "an unnamed flag changes nothing"
        );
        assert_eq!(resolved.network.interface.as_deref(), Some("en7"));
        assert_eq!(resolved.bench.port, 9000);
        assert_eq!(resolved.bench.results, PathBuf::from("/tmp/results"));
    }

    #[test]
    fn with_no_flags_and_no_file_nothing_is_invented() {
        let resolved = apply_flags(Config::default(), &cli());
        assert!(
            resolved.device.address.is_empty(),
            "there is no honest default for the address of a device nobody has named"
        );
        assert_eq!(resolved.network.interface, None);
        assert_eq!(resolved.bench.port, lunalux_config::DEFAULT_BENCH_PORT);
    }
}
