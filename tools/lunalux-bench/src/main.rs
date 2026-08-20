//! LunaLux Bench — the local web app that runs the hardware bench.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-bench.md`. It exists because
//! terminal scripts turned out to be a poor interface for hardware work:
//! they demanded jargon, made the operator run `curl` by hand, and then
//! failed silently. This does every protocol ritual itself, says in plain
//! language when something physical needs doing, verifies that it was done,
//! measures, and keeps the evidence.
//!
//! ```text
//! lunalux-bench --device 10.0.0.2 --iface en5
//! → open http://127.0.0.1:7810
//! ```

mod app;
mod arrival;
mod catalog;
mod clock;
mod counters;
mod measure;
mod results;
mod run;
mod server;
mod status;
mod ui;
mod verdict;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

/// LunaLux Bench: run the hardware bench from a browser.
#[derive(Parser)]
#[command(name = "lunalux-bench", version)]
struct Cli {
    /// Address of the video device's control interface.
    #[arg(long, default_value = "10.0.0.2")]
    device: String,

    /// Port the video device serves its control interface on.
    #[arg(long, default_value_t = 8090)]
    device_port: u16,

    /// Network interface the video arrives on, by kernel name.
    #[arg(long, default_value = "en5")]
    iface: String,

    /// Port to serve the page on.
    #[arg(long, default_value_t = 7810)]
    port: u16,

    /// Where to write results. Defaults to the repository's evidence
    /// directory, so runs land where every earlier bench run already is.
    #[arg(long, value_name = "DIR")]
    results: Option<PathBuf>,

    /// Print the page's address and exit — for checking the tool starts.
    #[arg(long)]
    check: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let results = cli
        .results
        .unwrap_or_else(|| PathBuf::from("fixtures/validation"));
    if let Err(e) = std::fs::create_dir_all(&results) {
        eprintln!(
            "lunalux-bench: cannot use {} for results: {e}",
            results.display()
        );
        return ExitCode::FAILURE;
    }

    // Loopback only: no auth, no remote access (goal doc).
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cli.port);
    if cli.check {
        println!("http://{addr}");
        return ExitCode::SUCCESS;
    }

    let app = app::App::new(&cli.device, cli.device_port, &cli.iface, results.clone());
    app.spawn_status_poller();

    println!("LunaLux Bench");
    println!("  device    {}:{}", cli.device, cli.device_port);
    println!("  interface {}", cli.iface);
    println!("  results   {}", results.display());
    println!();
    println!("  open http://{addr}");
    println!();
    println!("{}", app.status().headline);

    match server::serve(app, addr) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lunalux-bench: {message}");
            ExitCode::FAILURE
        }
    }
}
