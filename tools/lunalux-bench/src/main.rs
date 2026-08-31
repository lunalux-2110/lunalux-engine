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
use std::sync::Arc;

use clap::Parser;
use lunalux_bench::app::App;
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if cli.ps {
        return print_ps();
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

    // This machine's NMOS node (ADR 0018). Unlike the page it listens on
    // every interface, because a node nothing else on the network can reach
    // is not a node. A port that is already taken is *not* fatal: the bench
    // is a measurement tool first, and refusing to start it because
    // something else holds 7811 would be the tail wagging the dog.
    let node_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.node.port);
    let node_serving = match lunalux_bench::node::serve(app.node(), node_addr, {
        // ADR 0018: routing a stream to one of this machine's receivers is
        // what opens a viewer window for it. M6-07: switching on one of
        // its senders is what starts the pattern generator.
        let receiving = Arc::clone(&app);
        let sending = Arc::clone(&app);
        lunalux_bench::node::Actions::receivers(Arc::new(move |change| {
            receiving.apply_receiver_change(change)
        }))
        .with_senders(Arc::new(move |change| sending.apply_sender_change(change)))
    }) {
        Ok(()) => true,
        Err(message) => {
            eprintln!("lunalux-bench: {message}");
            false
        }
    };

    // Announcing it, so nobody has to type this machine's address either
    // (M6-03). Held for the life of the process: dropping it withdraws the
    // service. Not being able to advertise is not fatal — the node is
    // still there for anything that knows where to look.
    let host = lunalux_bench::node::host(&config);
    let advertisable = lunalux_bench::advertise::is_reachable_from_the_network(&host);
    if node_serving && !advertisable {
        // Not an error, and said as such: loopback is how every
        // self-contained check on this bench runs (M6-04).
        eprintln!(
            "lunalux-bench: {}",
            lunalux_bench::advertise::LOOPBACK_NOT_ADVERTISED
        );
    }
    let advertisement = (node_serving && advertisable)
        .then(|| {
            lunalux_bench::advertise::Advertisement::start(app.node(), &config.node_label(&host))
                .map(Arc::new)
                .map_err(|error| {
                    eprintln!(
                        "lunalux-bench: this machine's node is not being advertised: {error} — {}",
                        error.what_to_do()
                    );
                })
                .ok()
        })
        .flatten();
    // …and looking for everyone else's.
    app.spawn_discovery(advertisement.clone());
    // Every one of these means "this node's resources may come back with
    // different ids next time", which is exactly the sort of thing that is
    // invisible until a controller's routing mysteriously stops working.
    for warning in app.node().identity_warnings() {
        eprintln!("lunalux-bench: {warning}");
    }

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
    if node_serving {
        match &advertisement {
            Some(advertisement) => println!(
                "  nmos node port {} — advertised as \"{}\"",
                node_addr.port(),
                advertisement.advertised_name()
            ),
            None => println!(
                "  nmos node port {} (this machine, as an IS-04 node)",
                node_addr.port()
            ),
        }
    } else {
        println!("  nmos node not serving — see the message above");
    }
    println!();
    println!("  open http://{addr}");
    println!();
    println!("{}", app.status().headline);

    match serve(app, addr) {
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
            let carrier = match sender.has_carrier {
                Some(true) => "carrier ok",
                Some(false) => "NO CARRIER",
                None => "carrier unknown",
            };
            println!(
                "         sending to {} via {} ({carrier})",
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
            results: None,
            check: false,
            print_settings: false,
            ps: false,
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
