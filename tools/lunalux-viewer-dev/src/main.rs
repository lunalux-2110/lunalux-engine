//! `viewer-dev` — LunaLux's development viewer.
//!
//! ```text
//!   viewer-dev fixtures/bmd_1080p60_colorbars.pcap   replay a capture
//!   viewer-dev --sdp stream.sdp                      join a live stream
//!   viewer-dev --addr 239.10.10.1 --port 5004 \
//!              --width 1920 --height 1080            live, no SDP at hand
//!   viewer-dev --synthetic                           loopback test picture
//!   viewer-dev --drift-test 500                      ...with a sender whose
//!                                                    clock is 500 ppm fast
//! ```
//!
//! What it is for is in the library crate's docs and in ADR 0004: proving
//! the wgpu video path, from wire-native pgroups to a picture, with the
//! conversion validated against the CPU reference. `main` is only argument
//! handling.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lunalux_pcap as pcap;
use lunalux_viewer_dev::app;
use lunalux_viewer_dev::snapshot::Snapshot;
use lunalux_viewer_dev::source::{self, SourceSpec};

/// Default synthetic geometry: 64x36. Small and non-broadcast on purpose —
/// resolution independence is a manifesto point, and the cheapest way to
/// keep it honest is for the everyday development picture to be an odd
/// size.
const SYNTHETIC_SIZE: (u32, u32) = (64, 36);
const SYNTHETIC_FPS: u32 = 30;

/// LunaLux dev viewer: an ST 2110 stream in a window, with the pgroup → RGB
/// conversion running on the GPU.
#[derive(Parser)]
#[command(name = "viewer-dev", version)]
struct Cli {
    /// A pcap capture to replay, paced by its own timestamps. Its sidecar
    /// `.sdp` is used for geometry when there is one.
    pcap: Option<PathBuf>,

    /// SDP file describing a live stream to join.
    #[arg(long)]
    sdp: Option<PathBuf>,

    /// Generate a test stream on loopback and receive it — the live path
    /// with no hardware.
    #[arg(long)]
    synthetic: bool,

    /// Frame rate of the synthetic stream.
    #[arg(long, value_name = "FPS", default_value_t = SYNTHETIC_FPS)]
    synthetic_fps: u32,

    /// Run the synthetic sender with its clock deliberately offset from
    /// the rate it declares, in ppm (default 500, ten times a realistic
    /// free-running offset so the consequences arrive in a minute rather
    /// than in six). Implies --synthetic. Negative runs it slow.
    ///
    /// What to watch: the overlay's drift figure should settle at this
    /// value, the media offset should stay at zero (the sender's
    /// timestamps are honest; its clock is not), and repeats or skips
    /// should tick up at the rate the arithmetic predicts while the
    /// picture keeps moving and the queue stays put.
    ///
    /// `allow_negative_numbers` is what makes `--drift-test -500` mean a
    /// slow sender rather than an unknown `-5` flag; a mode whose whole
    /// point is a ± offset has to accept the minus sign.
    #[arg(
        long,
        value_name = "PPM",
        num_args = 0..=1,
        default_missing_value = "500",
        allow_negative_numbers = true
    )]
    drift_test: Option<f64>,

    /// Multicast group or unicast address: live manual mode, or picking one
    /// stream out of a capture that holds several.
    #[arg(long)]
    addr: Option<Ipv4Addr>,

    /// UDP port, with `--addr`.
    #[arg(long)]
    port: Option<u16>,

    /// Frame width in pixels. Overrides an SDP; required in manual mode.
    #[arg(long)]
    width: Option<u32>,

    /// Frame height in pixels. Overrides an SDP; required in manual mode.
    #[arg(long)]
    height: Option<u32>,

    /// Accept only this RTP payload type (live mode).
    #[arg(long)]
    payload_type: Option<u8>,

    /// Join on this interface, by kernel name (e.g. `en7`).
    #[arg(long)]
    iface: Option<String>,

    /// Play a capture once instead of looping it.
    #[arg(long)]
    once: bool,

    /// List the streams a capture contains and exit, without opening a
    /// window.
    #[arg(long)]
    list: bool,

    /// Close after this many seconds, printing the session counters. Makes
    /// a run repeatable instead of something to close by hand.
    #[arg(long, value_name = "SECONDS")]
    duration: Option<f64>,

    /// Write what the window is showing to this PNG, once the picture has
    /// settled. Press `s` in the window for another.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,

    /// How long to let the run settle before `--snapshot` fires. The
    /// default is enough for a picture and the once-a-second rate meters;
    /// the rate estimator needs twenty seconds or so before it calls
    /// itself locked, so a snapshot meant as evidence of the *drift*
    /// figure wants a larger number here.
    #[arg(long, value_name = "SECONDS")]
    snapshot_after: Option<f64>,
}

/// How long to let the viewer run before a `--snapshot` fires. Long enough
/// for the stream to be running and for the overlay's rate meters, which
/// publish once a second, to show numbers rather than dashes.
const SNAPSHOT_WARMUP: std::time::Duration = std::time::Duration::from_millis(2500);

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("viewer-dev: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if let (true, Some(path)) = (cli.list, cli.pcap.as_ref()) {
        return list_streams(path);
    }
    if cli.list {
        return Err("--list needs a capture file to list the streams of".to_string());
    }

    let spec = resolve(&cli)?;
    let source = source::start(&spec)?;
    eprintln!("viewer-dev: {}", source.description());

    let duration = cli
        .duration
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)));
    let warmup = cli
        .snapshot_after
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)))
        .unwrap_or(SNAPSHOT_WARMUP);
    let snapshot = cli.snapshot.clone().map(|path| Snapshot::new(path, warmup));
    let report = app::run(source, duration, snapshot)?;
    let stats = report.session;
    // The counters are the honest account of what was received; printing
    // them on exit means a session that looked fine but was quietly losing
    // packets does not get away with it.
    eprintln!(
        "viewer-dev: {} frames ok, {} damaged, {} dropped ({} consumer, {} no buffer, \
         {} partial start); {} packets placed, {} lost in {} events; rx {} packets, {} drops, \
         {} resyncs",
        stats.frames_completed,
        stats.frames_damaged,
        stats.frames_dropped(),
        stats.frames_dropped_consumer,
        stats.frames_dropped_no_buffer,
        stats.frames_dropped_partial_start,
        stats.packets_placed,
        stats.packets_lost,
        stats.loss_events,
        stats.rx.packets,
        stats.rx.drops(),
        stats.sequence_resyncs,
    );
    // And the clock account (ADR 0010): what the sender's rate turned out
    // to be, and what this display had to do about it.
    eprintln!(
        "viewer-dev: sender {} ({} state, {} baseline frames, {} estimator resets); \
         display {} shown / {} repeated / {} skipped / {} resyncs; \
         latency p50 {} p99 {} max {} over {} frames",
        describe_rate(&stats.rate),
        stats.rate.state,
        stats.rate.baseline_frames,
        stats.rate.resets,
        report.pacing.frames_shown,
        report.pacing.frames_repeated,
        report.pacing.frames_skipped_pacing,
        report.pacing.schedule_resyncs,
        describe_ms(stats.latency.p50_ns),
        describe_ms(stats.latency.p99_ns),
        describe_ms(stats.latency.max_ns),
        stats.latency.samples,
    );
    Ok(())
}

/// The rate line of the exit report, or an honest "not measured" when the
/// run was too short to have measured anything.
fn describe_rate(rate: &lunalux_stream::RateEstimate) -> String {
    match (rate.source_fps(), rate.drift_ppm()) {
        (Some(fps), Some(drift)) => match rate.media_ppm() {
            Some(media) => {
                format!("{fps:.4} fps, drift {drift:+.1} ppm, media {media:+.1} ppm vs the SDP")
            }
            None => format!("{fps:.4} fps, drift {drift:+.1} ppm (no declared rate to compare to)"),
        },
        _ => "not measured (too few frames)".to_string(),
    }
}

fn describe_ms(ns: Option<u64>) -> String {
    match ns {
        Some(ns) => format!("{:.1}ms", ns as f64 / 1e6),
        None => "--".to_string(),
    }
}

/// Which source the flags describe. Ambiguity is an error rather than a
/// precedence rule nobody remembers.
fn resolve(cli: &Cli) -> Result<SourceSpec, String> {
    // --drift-test is --synthetic with an offset clock, so it counts as
    // the same source rather than as a fourth one.
    let synthetic = cli.synthetic || cli.drift_test.is_some();
    let named_sources = [cli.pcap.is_some(), cli.sdp.is_some(), synthetic]
        .iter()
        .filter(|on| **on)
        .count();
    if named_sources > 1 {
        return Err(
            "give one source: a capture file, --sdp, or --synthetic/--drift-test (not several)"
                .to_string(),
        );
    }

    if synthetic {
        return Ok(SourceSpec::Synthetic {
            width: cli.width.unwrap_or(SYNTHETIC_SIZE.0),
            height: cli.height.unwrap_or(SYNTHETIC_SIZE.1),
            fps: cli.synthetic_fps,
            drift_ppm: cli.drift_test.unwrap_or(0.0),
        });
    }
    if let Some(path) = &cli.pcap {
        return Ok(SourceSpec::Pcap {
            path: path.clone(),
            sdp: cli.sdp.clone(),
            addr: cli.addr,
            port: cli.port,
            width: cli.width,
            height: cli.height,
            looping: !cli.once,
        });
    }
    if cli.sdp.is_some() || cli.addr.is_some() {
        return Ok(SourceSpec::Live {
            sdp: cli.sdp.clone(),
            addr: cli.addr,
            port: cli.port,
            width: cli.width,
            height: cli.height,
            payload_type: cli.payload_type,
            iface: cli.iface.clone(),
        });
    }
    Err(
        "nothing to show: give a capture file, --sdp <file>, --addr/--port/--width/--height, \
         or --synthetic"
            .to_string(),
    )
}

fn list_streams(path: &PathBuf) -> Result<(), String> {
    let data = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let found =
        pcap::destinations(&data).map_err(|e| format!("reading {}: {e}", path.display()))?;
    if found.is_empty() {
        println!("{}: no IPv4/UDP packets", path.display());
        return Ok(());
    }
    println!("{}:", path.display());
    for ((ip, port), packets) in found {
        println!("  {ip}:{port}  {packets} packets");
    }
    Ok(())
}
