//! `viewer-dev` — LunaLux's development viewer.
//!
//! ```text
//!   viewer-dev                                       LunaLux Viewer: its
//!                                                    windows, as left (V-06)
//!   viewer-dev --auto                                the configured device's
//!                                                    live channel
//!   viewer-dev fixtures/bmd_1080p60_colorbars.pcap   replay a capture
//!   viewer-dev --sdp stream.sdp                      join a live stream
//!   pbpaste | viewer-dev --sdp -                     ...one from the clipboard
//!   viewer-dev --stream "Camera 1"                   ...one this machine saved
//!   viewer-dev --sdp a.sdp --sdp b.sdp --sdp c.sdp   ...three at once
//!   viewer-dev --width 1920 --height 1080            live on the group the
//!                                                    settings file names
//!   viewer-dev --addr 239.21.10.1 --port 5004 \
//!              --width 1920 --height 1080            ...or a named group
//!   viewer-dev --sdp stream.sdp --fullscreen         ...filling the monitor
//!   viewer-dev --synthetic                           loopback test picture
//!   viewer-dev --synthetic --streams 3               ...three of them
//!   viewer-dev --drift-test 500                      ...with a sender whose
//!                                                    clock is 500 ppm fast
//!   viewer-dev --profile-upload                      what a frame costs to
//!                                                    put on the GPU
//! ```
//!
//! What it is for is in the library crate's docs and in ADR 0004: proving
//! the wgpu video path, from wire-native pgroups to a picture, with the
//! conversion validated against the CPU reference. `main` is only argument
//! handling.
//!
//! # Several streams, and the limit that remains
//!
//! Give several sources and they are received by **one** engine: one RX
//! thread, one BPF tap, N flows demuxed in userspace, and one window with
//! the pictures in a grid. That matters on Darwin, where a tap costs the
//! kernel work on *every* packet the interface carries rather than only
//! the ones that tap wants — M4-08 measured three separate taps on one
//! interface at 37.6% loss where one shared tap lost nothing.
//!
//! **The sharing stops at the process boundary.** Three `viewer-dev`
//! processes are three taps however they were started, and so are a
//! `viewer-dev` and a `probe live` running side by side. Watching several
//! streams therefore means *one* process with several `--sdp` flags, not
//! several processes — which is what `lunalux-bench`'s Watch button now
//! does. Whether a shared receive daemon should lift that limit for
//! separate applications is an open question; see this task's
//! SESSION-NOTES.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use lunalux_config::Config;
use lunalux_nmos::{NmosClient, TcpTransport};
use lunalux_pcap as pcap;
use lunalux_view::app::{self, upload_line};
use lunalux_view::autopick::{self, AutoSource};
use lunalux_view::profile;
use lunalux_view::snapshot::Snapshot;
use lunalux_view::source::{self, SdpInput, SourceSpec};

mod autostart;
mod console;
mod page;
mod report;
mod saved;
mod viewer;

/// Default synthetic geometry: 64x36. Small and non-broadcast on purpose —
/// resolution independence is a manifesto point, and the cheapest way to
/// keep it honest is for the everyday development picture to be an odd
/// size.
const SYNTHETIC_SIZE: (u32, u32) = (64, 36);
const SYNTHETIC_FPS: u32 = 30;

/// LunaLux dev viewer: ST 2110 streams in a window, with the pgroup → RGB
/// conversion running on the GPU.
#[derive(Parser)]
#[command(name = "viewer-dev", version)]
struct Cli {
    /// Settings file to read instead of this machine's own
    /// (`~/Library/Application Support/LunaLux/config.toml` on macOS).
    /// Every flag below still overrides what it says.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Exit as soon as this pid is gone (P-03). Set automatically by
    /// `lunalux-bench` on every process it launches, so a viewer never
    /// outlives a Bench that crashed instead of quitting; not meant to be
    /// typed by hand.
    #[arg(long, value_name = "PID", hide = true)]
    watch_parent: Option<u32>,

    /// Capture files to replay, paced by their own timestamps. Each
    /// sidecar `.sdp` is used for geometry when there is one. Give
    /// several and they are shown side by side.
    pcap: Vec<PathBuf>,

    /// SDP files describing live streams to join, or `-` to read one SDP
    /// from standard input — for the stream an operator was handed in an
    /// email and has on the clipboard rather than on disk. Repeat the flag
    /// to watch several streams at once: they share one receive thread and
    /// one capture tap, which is the whole reason to prefer one viewer
    /// with three streams over three viewers.
    #[arg(long)]
    sdp: Vec<PathBuf>,

    /// Names of streams saved on this machine (LunaLux Bench's "Save this
    /// stream", or a `.sdp` dropped into the streams folder by hand).
    /// Repeat for several, and mix freely with `--sdp`. `--list-streams`
    /// shows what there is.
    #[arg(long, value_name = "NAME")]
    stream: Vec<String>,

    /// List the streams saved on this machine and exit.
    #[arg(long)]
    list_streams: bool,

    /// Generate a test stream on loopback and receive it — the live path
    /// with no hardware.
    #[arg(long)]
    synthetic: bool,

    /// How many synthetic streams to generate, for exercising the
    /// multi-stream path with no hardware. Only meaningful with
    /// `--synthetic` or `--drift-test`.
    #[arg(long, value_name = "N", default_value_t = 1)]
    streams: usize,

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
    /// stream out of a capture that holds several. In live manual mode it
    /// defaults to the first group of the settings file's receive range.
    #[arg(long)]
    addr: Option<Ipv4Addr>,

    /// UDP port, with `--addr`. In live manual mode it defaults to the
    /// settings file's receive port.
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

    /// Join on this interface, by kernel name (e.g. `en7`). Defaults to
    /// the settings file's interface.
    #[arg(long)]
    iface: Option<String>,

    /// Where to look for codec plugins, instead of
    /// `~/Library/Application Support/LunaLux/codecs` (Mac) or
    /// `~/.local/share/lunalux/codecs` (Linux).
    ///
    /// Only consulted for a **compressed** stream (MV-02): an SDP whose
    /// encoding needs a codec — `video/pyrowave` — opens a compressed
    /// session, and anything else takes the uncompressed path this viewer
    /// has always taken. Which kind a stream is, is the stream's to say,
    /// not a flag's.
    #[arg(long, value_name = "DIR")]
    codec_dir: Option<PathBuf>,

    /// The port this machine's node service answers on — LunaLux's page
    /// port — where Viewer's windows are put on the network and a Watch
    /// window reports what it receives. Defaults to the settings file's
    /// `[bench] port`.
    #[arg(long, value_name = "PORT", alias = "engine-port")]
    node_service_port: Option<u16>,

    /// Serve LunaLux Viewer's settings page on this port (or the next free
    /// one) instead of the saved one, 7810 unless changed.
    #[arg(long, value_name = "PORT")]
    page_port: Option<u16>,

    /// Open LunaLux Viewer without putting its windows on the network.
    /// For a machine with no LunaLux running, and for tests.
    #[arg(long, hide = true)]
    no_nmos: bool,

    /// Open the configured device's live channel instead of a viewer
    /// window: R-02's auto-pick, which was what a bare launch did before
    /// V-05. A picker when several channels are live.
    #[arg(long)]
    auto: bool,

    /// Whose destination this window is — shown on the no-signal card so a
    /// black window can introduce itself ("Viewer 1 · LunaLux (10.0.0.100)").
    /// Set by LunaLux Bench when a controller routes to one of this
    /// machine's receivers; a hand-started viewer has no need of it.
    #[arg(long)]
    identity: Option<String>,

    /// Fill the monitor, with no title bar or border.
    ///
    /// Borderless: the window takes the display's current mode rather than
    /// asking for one of its own, so nothing about the operator's desktop
    /// changes and no monitor blanks to re-train a link. `q` or `esc`
    /// still quits, which is the only way out worth having when there is
    /// no close button.
    ///
    /// This does not raise the frame rate. A window presents at the
    /// display's refresh, so a 60 fps stream on a 30 Hz panel shows every
    /// second frame fullscreen exactly as it does windowed — read the
    /// overlay's `display` line, which reports what was actually shown.
    /// A 4K monitor stuck at 30 Hz is often its cable: the-brain's was a
    /// DisplayPort cable that could not carry 4K at 60, not the panel.
    #[arg(long)]
    fullscreen: bool,

    /// Play a capture once instead of looping it.
    #[arg(long)]
    once: bool,

    /// List the streams a capture contains and exit, without opening a
    /// window.
    #[arg(long)]
    list: bool,

    /// Measure what a frame costs to put on the GPU and exit, without a
    /// window or a stream. Give geometries as `WIDTHxHEIGHT`; with none,
    /// 1920x1080 and 3840x2160 are profiled.
    #[arg(long, value_name = "WxH", num_args = 0..)]
    profile_upload: Option<Vec<String>>,

    /// Close after this many seconds, printing the session counters. Makes
    /// a run repeatable instead of something to close by hand.
    #[arg(long, value_name = "SECONDS")]
    duration: Option<f64>,

    /// Write what the window is showing to this PNG, once the picture has
    /// settled. Press `s` in the window for another.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,

    /// Measure how long this window takes to answer input while it runs,
    /// and print it on exit (P-02).
    ///
    /// The number is the wait before a mousedown could start a window
    /// drag: how long the event loop is unavailable to its own run loop.
    /// Pair it with `--duration` for a repeatable measurement, and with
    /// `--synthetic --streams 3 --width 1920 --height 1080
    /// --synthetic-fps 60` for the load P-02 sets its bar at.
    #[arg(long)]
    input_latency: bool,

    /// Resize the window every SECONDS while the run lasts, to show that
    /// resizing does not disturb the streams (P-02).
    ///
    /// Not a substitute for a person dragging a corner — that puts AppKit
    /// into its own tracking loop and this does not — but it does drive
    /// the part that was at risk: the surface being reconfigured while
    /// frames keep arriving. Read the session counters afterwards, which
    /// is what it is for.
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "0.25")]
    resize_stress: Option<f64>,

    /// Close the window this many seconds in, as if its close button had
    /// been clicked (V-02). Not `--duration`: that is the render thread
    /// deciding the run is over, and this is the window thread deciding
    /// mid-pass, which is the path that used to hang. It exists so
    /// `tests/shutdown.rs` can drive that path without an accessibility
    /// API to click a real button with; there is no reason to type it.
    #[arg(long, value_name = "SECONDS", hide = true)]
    close_as_if_clicked: Option<f64>,

    /// How long to let the run settle before `--snapshot` fires. The
    /// default is enough for a picture and the once-a-second rate meters;
    /// the rate estimator needs twenty seconds or so before it calls
    /// itself locked, so a snapshot meant as evidence of the *drift*
    /// figure wants a larger number here.
    #[arg(long, value_name = "SECONDS")]
    snapshot_after: Option<f64>,

    /// Write this run's diagnostics to a JSON Lines file: `--log` for the
    /// default location under this machine's results folder, or
    /// `--log <path>` for a file of your choosing. Off unless asked for,
    /// and costs the render and receive paths nothing when off.
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
    log: Option<Option<PathBuf>>,
}

/// How long to let the viewer run before a `--snapshot` fires. Long enough
/// for the stream to be running and for the overlay's rate meters, which
/// publish once a second, to show numbers rather than dashes.
const SNAPSHOT_WARMUP: std::time::Duration = std::time::Duration::from_millis(2500);

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(parent_pid) = cli.watch_parent {
        if viewer_app(&cli) {
            // LunaLux Viewer has a clean quit, and windows on the node to
            // take off before it exits (P-08): its parent going is a quit,
            // as a signal is (MV-27's `watch_and_quit`). The signals are
            // held first, while this is still one thread, so the watcher
            // thread is not one a `SIGTERM` could kill the process through.
            lunalux_view::termination::hold_termination_signals();
            lunalux_view::parent_watch::watch_and_quit("viewer-dev", parent_pid);
        } else {
            // A dev viewer has neither: nothing on the node, no quit of its
            // own for a signal to ask for. `_exit` (P-07) is its quit.
            lunalux_view::parent_watch::watch(parent_pid);
        }
    }
    let outcome = run(cli);
    // Closed here rather than left to the process exiting, so the file an
    // operator carries away is complete — including a startup error, which
    // is exactly the run someone will want to send somebody else.
    if let Err(message) = &outcome {
        if lunalux_log::is_on() {
            lunalux_log::event("failed").message(message.clone()).emit();
        }
    }
    lunalux_log::stop();
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("viewer-dev: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Opens this run's log, with everything the viewer has already resolved
/// written into the header.
///
/// The answers, not the flags: which interface was really chosen, and what
/// each stream turned out to be. Reconstructing those afterwards is what
/// R-28 and P-05 had to do, and what L-01 exists to stop.
fn start_log(
    dest: Option<&Path>,
    settings: &lunalux_config::Loaded,
    cli: &Cli,
    specs: &[source::SourceSpec],
) {
    let results = settings.config.results_dir(None);
    let mut options =
        lunalux_log::LogOptions::new(lunalux_log::log_dir(&results), "viewer", lunalux_log::BUILD)
            .at(dest.map(Path::to_path_buf))
            .setting("results", results.display().to_string())
            .setting("settings_file", settings.path.display().to_string())
            .maybe_setting("interface", settings.config.interface(cli.iface.as_deref()))
            .maybe_setting("identity", cli.identity.clone())
            .setting("streams", specs.len().to_string());
    for (index, spec) in specs.iter().enumerate() {
        options = options.setting(format!("stream_{index}"), spec.describe());
    }
    lunalux_log::start_or_say(options);
}

fn run(cli: Cli) -> Result<(), String> {
    if let Some(geometries) = &cli.profile_upload {
        let geometries = if geometries.is_empty() {
            profile::DEFAULT_GEOMETRIES.to_vec()
        } else {
            geometries
                .iter()
                .map(|text| profile::parse_geometry(text))
                .collect::<Result<Vec<_>, _>>()?
        };
        return profile::run(&geometries);
    }
    if cli.list {
        let [path] = cli.pcap.as_slice() else {
            return Err("--list needs exactly one capture file to list the streams of".to_string());
        };
        return list_capture_streams(path);
    }

    // Read, never written: `viewer-dev` is a developer's tool and should
    // not leave a settings file behind. LunaLux Bench creates it.
    let settings = Config::open(cli.config.as_deref()).map_err(|e| e.to_string())?;
    for warning in &settings.warnings {
        lunalux_log::say!("viewer-dev: {} — {warning}", settings.path.display());
    }
    let library = settings.config.stream_library(None);
    if cli.list_streams {
        print!("{}", list_saved_streams(&library));
        return Ok(());
    }
    // LunaLux Viewer (V-06): with no source named and no `--auto`, this
    // is the application — every window it had open, as it was left.
    // That is what a double-clicked `LunaLux Viewer.app` and Viewer's icon
    // in a Linux app grid produce (their launchers' `Exec` is the bare
    // binary, on purpose — LX-05): windows, not a search for a source that
    // closes when it finds none.
    if viewer_app(&cli) {
        return viewer::run(viewer::Options {
            config_path: settings.path.clone(),
            iface: settings.config.interface(cli.iface.as_deref()),
            codec_dir: cli.codec_dir.clone(),
            node_service_port: settings.config.bench_port(cli.node_service_port),
            page_port: cli.page_port,
            nmos: !cli.no_nmos,
            results: settings.config.results_dir(None),
        });
    }
    // The one other case with no terminal to read an error, or ask a
    // question, from (R-02): `--auto` from a launcher.
    let bundle_launch = !std::io::IsTerminal::is_terminal(&std::io::stderr());
    let specs = resolve(&cli, &settings.config, &library, bundle_launch)?;
    // Opened before the sources start, so the header describes the run
    // from its first moment and every stream joining is inside the file.
    if let Some(dest) = &cli.log {
        start_log(dest.as_deref(), &settings, &cli, &specs);
    }
    let sources = source::start(&specs)?;
    for stream in sources.streams() {
        lunalux_log::say!("viewer-dev: {}", stream.description());
    }
    // N-14: a half-second report of what each stream received, so this
    // window's Utilization row is measured too rather than estimated from
    // its stream's declared format. Harmless with no engine behind it, or
    // one not currently watching these channels (best effort, silent).
    report::spawn_watch_reporter(
        settings.config.bench_port(cli.node_service_port),
        sources.streams().to_vec(),
    );

    let duration = cli
        .duration
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)));
    let warmup = cli
        .snapshot_after
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)))
        .unwrap_or(SNAPSHOT_WARMUP);
    let snapshot = cli.snapshot.clone().map(|path| Snapshot::new(path, warmup));
    let report = app::run(
        sources,
        app::RunOptions {
            duration,
            snapshot,
            who: app::WindowIdentity {
                identity: cli.identity.clone(),
                iface: settings.config.interface(cli.iface.as_deref()),
            },
            measure_input_latency: cli.input_latency,
            fullscreen: cli.fullscreen,
            resize_stress: cli
                .resize_stress
                .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.05))),
            close_as_if_clicked: cli
                .close_as_if_clicked
                .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0))),
            // The dev viewer has no layout of its own and is not patched
            // while it runs: it gets the grid it has always drawn, and the
            // chrome that goes with it (MV-01).
            ..Default::default()
        },
    )?;
    let several = report.streams.len() > 1;
    for stream in &report.streams {
        // With one stream the report reads as it always has; with several
        // every line has to say which stream it is about, or three sets of
        // counters are three anonymous paragraphs.
        let prefix = if several {
            format!("[{}] ", stream.label)
        } else {
            String::new()
        };
        let stats = &stream.session;
        // The counters are the honest account of what was received; printing
        // them on exit means a session that looked fine but was quietly losing
        // packets does not get away with it.
        //
        // `drops()` deliberately excludes kernel-side loss (see
        // `RxStatsSnapshot::drops`), so the tap's own overruns are printed
        // beside it rather than folded in. Without that second number a run
        // reads "0 drops" whether the packets died in our BPF buffer or never
        // arrived at all — which is exactly the distinction P-05 needed, and
        // could not make from the six runs recorded before this line changed.
        lunalux_log::say!(
            "viewer-dev: {prefix}{} frames ok, {} damaged, {} dropped ({} consumer, {} no buffer, \
             {} partial start); {} packets placed, {} lost in {} events; rx {} packets, {} drops, \
             {} kernel-tap drops, {} resyncs",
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
            stats.rx.drops_bpf_kernel,
            stats.sequence_resyncs,
        );
        // And the clock account (ADR 0010): what the sender's rate turned out
        // to be, and what this display had to do about it.
        lunalux_log::say!(
            "viewer-dev: {prefix}sender {} ({} state, {} baseline frames, {} estimator resets); \
             display {} shown / {} repeated / {} skipped / {} resyncs; \
             latency p50 {} p99 {} max {} over {} frames",
            describe_rate(&stats.rate),
            stats.rate.state,
            stats.rate.baseline_frames,
            stats.rate.resets,
            stream.pacing.frames_shown,
            stream.pacing.frames_repeated,
            stream.pacing.frames_skipped_pacing,
            stream.pacing.schedule_resyncs,
            describe_ms(stats.latency.p50_ns),
            describe_ms(stats.latency.p99_ns),
            describe_ms(stats.latency.max_ns),
            stats.latency.samples,
        );
        // And what the display path itself cost, which is the other half
        // of a multi-stream viewer's bill (research 06 item 3).
        lunalux_log::say!(
            "viewer-dev: {prefix}upload {} over {} frames",
            upload_line(stream.upload),
            stream.upload.frames,
        );
    }
    // Not per stream: this is what the *window* did, and it is the one
    // number a person feels directly (P-02).
    if let Some(latency) = report.input_latency {
        lunalux_log::say!(
            "viewer-dev: input latency once running — {}",
            latency.settled
        );
        lunalux_log::say!(
            "viewer-dev: input latency including startup — {}",
            latency.whole_run
        );
    }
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

/// Whether this run is LunaLux Viewer, the application (V-06), rather
/// than a window on sources the command line names: nothing named at all,
/// and no `--auto`.
fn viewer_app(cli: &Cli) -> bool {
    let named = !cli.pcap.is_empty()
        || !cli.sdp.is_empty()
        || !cli.stream.is_empty()
        || cli.synthetic
        || cli.drift_test.is_some()
        || cli.addr.is_some()
        || cli.port.is_some()
        || cli.width.is_some()
        || cli.height.is_some();
    !named && !cli.auto
}

/// Which sources the flags describe. Ambiguity is an error rather than a
/// precedence rule nobody remembers.
///
/// Turns the command line into the streams to show, taking anything it
/// left unsaid from `settings` — the project's precedence rule, now
/// assembled from two briefs into one order: an **explicit source** named
/// on the command line wins outright (a capture file; `--sdp`/`--stream
/// <name>` off `library`; or the manual `--addr`/`--port`/`--width`/
/// `--height` flags). With none of those given, control passes to
/// [`resolve_from_device`] for **configured device auto-pick** — it asks
/// the settings file's device what is live and opens it directly when
/// exactly one channel is. Only when that is still ambiguous, or there is
/// nothing live, or no device is configured at all, does it fall to the
/// **R-02 dialog path**: a native dialog when `bundle_launch` says there is
/// no terminal to read text from, plain stderr otherwise.
fn resolve(
    cli: &Cli,
    settings: &Config,
    library: &lunalux_config::StreamLibrary,
    bundle_launch: bool,
) -> Result<Vec<SourceSpec>, String> {
    // --drift-test is --synthetic with an offset clock, so it counts as
    // the same source rather than as a fourth one.
    let synthetic = cli.synthetic || cli.drift_test.is_some();
    // `--sdp` and `--stream` are the same kind of source said two ways —
    // an SDP on disk and one this machine saved — so they count together
    // and can be mixed in one window.
    let live_sdps = !cli.sdp.is_empty() || !cli.stream.is_empty();
    let named_sources = [!cli.pcap.is_empty(), live_sdps, synthetic]
        .iter()
        .filter(|on| **on)
        .count();
    if named_sources > 1 {
        return Err(
            "give one kind of source: capture files, --sdp/--stream, or \
             --synthetic/--drift-test (not several kinds)"
                .to_string(),
        );
    }

    if synthetic {
        if cli.streams == 0 {
            return Err("--streams 0 would show nothing".to_string());
        }
        return Ok((0..cli.streams)
            .map(|_| SourceSpec::Synthetic {
                width: cli.width.unwrap_or(SYNTHETIC_SIZE.0),
                height: cli.height.unwrap_or(SYNTHETIC_SIZE.1),
                fps: cli.synthetic_fps,
                drift_ppm: cli.drift_test.unwrap_or(0.0),
            })
            .collect());
    }

    // The per-stream overrides describe *one* stream, so they are refused
    // rather than silently applied to all of them: `--width 1280` across
    // three SDPs that each declare their own geometry is a mistake with no
    // sensible reading.
    let overrides = [
        cli.addr.is_some().then_some("--addr"),
        cli.port.is_some().then_some("--port"),
        cli.width.is_some().then_some("--width"),
        cli.height.is_some().then_some("--height"),
        cli.payload_type.is_some().then_some("--payload-type"),
    ];
    let overrides: Vec<&str> = overrides.into_iter().flatten().collect();
    let count = cli.pcap.len().max(cli.sdp.len() + cli.stream.len());
    if count > 1 && !overrides.is_empty() {
        return Err(format!(
            "{} describes one stream, so it cannot be given alongside {count} sources — put the \
             geometry in each stream's SDP instead",
            overrides.join("/")
        ));
    }

    if !cli.pcap.is_empty() {
        // One `--sdp` describing one capture is the sidecar override; more
        // than one capture means each uses its own sidecar.
        let sdp = (cli.pcap.len() == 1)
            .then(|| cli.sdp.first().cloned())
            .flatten();
        return Ok(cli
            .pcap
            .iter()
            .map(|path| SourceSpec::Pcap {
                path: path.clone(),
                sdp: sdp.clone(),
                addr: cli.addr,
                port: cli.port,
                width: cli.width,
                height: cli.height,
                looping: !cli.once,
            })
            .collect());
    }
    if live_sdps {
        let mut inputs = Vec::with_capacity(cli.sdp.len() + cli.stream.len());
        for path in &cli.sdp {
            inputs.push(read_sdp_argument(path)?);
        }
        for name in &cli.stream {
            let saved = library.load(name)?;
            inputs.push(SdpInput {
                what: format!("the saved stream \"{}\"", saved.name),
                text: saved.sdp,
                name: None,
            });
        }
        return Ok(inputs
            .into_iter()
            .map(|sdp| SourceSpec::Live {
                sdp: Some(sdp),
                addr: None,
                port: None,
                width: cli.width,
                height: cli.height,
                payload_type: cli.payload_type,
                iface: settings.interface(cli.iface.as_deref()),
                codec_dir: cli.codec_dir.clone(),
            })
            .collect());
    }
    // Live manual mode. Geometry is what marks it — no settings file can
    // know a stream's size — and *where* to listen then comes from the
    // flags if they were given and from the receive range if they were
    // not, so a configured machine needs only `--width`/`--height`.
    let manual =
        cli.addr.is_some() || cli.port.is_some() || (cli.width.is_some() && cli.height.is_some());
    if manual {
        let bind = settings.receive_destination(cli.addr, cli.port);
        return Ok(vec![SourceSpec::Live {
            sdp: None,
            addr: Some(*bind.ip()),
            port: Some(bind.port()),
            width: cli.width,
            height: cli.height,
            payload_type: cli.payload_type,
            iface: settings.interface(cli.iface.as_deref()),
            codec_dir: cli.codec_dir.clone(),
        }]);
    }
    resolve_from_device(settings, bundle_launch, cli.codec_dir.as_deref())
}

/// No source was named at all — R-02's "opens on the configured source, or
/// a picker if there is none," the whole reason a double-clicked
/// `LunaLux Viewer.app` with zero arguments can show anything.
fn resolve_from_device(
    settings: &Config,
    bundle_launch: bool,
    codec_dir: Option<&std::path::Path>,
) -> Result<Vec<SourceSpec>, String> {
    if settings.device.address.trim().is_empty() {
        let message = "No device control address is set, so there is nothing to auto-pick a \
                        source from. Pass --synthetic for a loopback test picture, or --sdp/\
                        --addr to join a stream directly — neither needs a device. To have \
                        LunaLux Viewer find a device's stream on its own, open LunaLux Bench \
                        and set its control address in Settings."
            .to_string();
        if bundle_launch {
            dialog::explain("LunaLux Viewer has no source yet", &message);
        }
        return Err(message);
    }

    let device: NmosClient<TcpTransport> =
        NmosClient::connect(settings.device.address.trim(), settings.device.port);
    match autopick::discover(&device) {
        AutoSource::Found { sdp, label } => {
            lunalux_log::say!("viewer-dev: opening the configured source — {label}");
            live_spec_from_sdp(&sdp, &label, settings, codec_dir)
        }
        AutoSource::NothingLive => {
            let message = format!(
                "{} answers, but nothing is transmitting right now. Start a source and try \
                 again, or open LunaLux Bench to check the device.",
                device.endpoint()
            );
            if bundle_launch {
                dialog::explain("Nothing to show", &message);
            }
            Err(message)
        }
        AutoSource::Ambiguous(candidates) => {
            let names: Vec<String> = candidates
                .iter()
                .map(|s| s.display_name().to_string())
                .collect();
            if !bundle_launch {
                return Err(format!(
                    "several channels are live ({}) — pass --sdp for the one to show",
                    names.join(", ")
                ));
            }
            let Some(chosen) = dialog::choose(
                "LunaLux Viewer",
                "Several channels are live — which one?",
                &names,
            ) else {
                return Err("no source was chosen".to_string());
            };
            let sender = candidates
                .iter()
                .find(|s| s.display_name() == chosen)
                .ok_or_else(|| format!("{chosen} is not one of the channels offered"))?;
            let sdp = device
                .transport_file(sender)
                .map_err(|e| format!("{e} {}", e.what_to_do()))?;
            live_spec_from_sdp(&sdp, sender.display_name(), settings, codec_dir)
        }
        AutoSource::Unreachable(reason) => {
            let message = format!("Could not reach the configured device: {reason}");
            if bundle_launch {
                dialog::explain("LunaLux Viewer could not start", &message);
            }
            Err(message)
        }
    }
}

/// Wraps a fetched transport file as the one live source `app::run` needs —
/// the last step shared by the "exactly one channel live" and "operator
/// picked one" paths above. The text travels directly, the same as every
/// other way an SDP reaches this tool (R-03's `SdpInput` — a file, standard
/// input, or a saved stream are not a different code path from this one).
fn live_spec_from_sdp(
    sdp: &str,
    label: &str,
    settings: &Config,
    codec_dir: Option<&std::path::Path>,
) -> Result<Vec<SourceSpec>, String> {
    Ok(vec![SourceSpec::Live {
        sdp: Some(SdpInput {
            what: format!("the configured source \"{label}\""),
            text: sdp.to_string(),
            name: None,
        }),
        addr: None,
        port: None,
        width: None,
        height: None,
        payload_type: None,
        iface: settings.interface(None),
        codec_dir: codec_dir.map(std::path::Path::to_path_buf),
    }])
}

/// A native "ask" or "tell" for the one moment a double-clicked app has no
/// terminal to do either in (R-02's first-run requirement: explain what is
/// needed and offer to fix it, never just fail with an error nobody sees).
#[cfg(target_os = "macos")]
mod dialog {
    use std::process::Command;

    /// AppleScript's `choose from list`. `None` on Cancel, on an empty
    /// option list, or if AppleScript itself could not be run.
    pub fn choose(title: &str, prompt: &str, options: &[String]) -> Option<String> {
        if options.is_empty() {
            return None;
        }
        let list = options
            .iter()
            .map(|o| format!("\"{}\"", escape(o)))
            .collect::<Vec<_>>()
            .join(", ");
        let script = format!(
            "choose from list {{{list}}} with title \"{}\" with prompt \"{}\"",
            escape(title),
            escape(prompt)
        );
        let output = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
        // A cancelled `choose from list` prints the literal word "false".
        (!answer.is_empty() && answer != "false").then_some(answer)
    }

    /// A one-button explanation, for the errors that must never be silent.
    pub fn explain(title: &str, message: &str) {
        let script = format!(
            "display dialog \"{}\" with title \"{}\" buttons {{\"OK\"}} default button \"OK\"",
            escape(message),
            escape(title)
        );
        let _ = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .output();
    }

    /// AppleScript string literals only need their own quote escaped;
    /// there is no other special character in what this module ever
    /// passes it (device names, and sentences this crate wrote itself).
    fn escape(text: &str) -> String {
        text.replace('"', "'")
    }
}

/// The same ask and tell on a Linux desktop (LX-05), so a viewer launched
/// from its icon in the app grid — which, like a double-clicked `.app`,
/// has no terminal — explains itself the way the Mac one does rather than
/// failing where nobody can see.
///
/// `zenity` is GNOME's dialog tool, installed with the Ubuntu desktop, and
/// is to this module what `osascript` is to the macOS one: a program run
/// for its answer, not a library linked in. Where it is missing, or cannot
/// reach a display, this falls back to stderr — the CLI path every other
/// platform already uses — so the dialog is never the only place a
/// sentence goes.
#[cfg(target_os = "linux")]
mod dialog {
    use std::process::Command;

    /// `zenity --list`. `None` on Cancel, on an empty option list, or if
    /// zenity could not be run at all.
    pub fn choose(title: &str, prompt: &str, options: &[String]) -> Option<String> {
        if options.is_empty() {
            return None;
        }
        let output = Command::new("zenity")
            .arg("--list")
            .arg(format!("--title={title}"))
            .arg(format!("--text={prompt}"))
            .arg("--column=Channel")
            .arg("--hide-header")
            .args(options)
            .output()
            .ok()?;
        // A cancelled or closed list exits non-zero with nothing printed.
        if !output.status.success() {
            return None;
        }
        let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!answer.is_empty()).then_some(answer)
    }

    /// A one-button explanation, for the errors that must never be silent.
    /// Said on stderr as well, for a launch that did come from a terminal.
    pub fn explain(title: &str, message: &str) {
        lunalux_log::say!("viewer-dev: {title}: {message}");
        // `--no-markup`: the messages carry device names and addresses,
        // and an `&` in one must not be read as Pango markup and refused.
        let _ = Command::new("zenity")
            .arg("--info")
            .arg(format!("--title={title}"))
            .arg(format!("--text={message}"))
            .arg("--no-markup")
            .arg("--width=420")
            .output();
    }
}

/// Anywhere else there is no dialog tool this knows, so this falls back to
/// stderr — the CLI path.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod dialog {
    pub fn choose(_title: &str, _prompt: &str, _options: &[String]) -> Option<String> {
        None
    }

    pub fn explain(title: &str, message: &str) {
        lunalux_log::say!("viewer-dev: {title}: {message}");
    }
}

/// One `--sdp` argument: a file, or `-` for standard input.
///
/// Standard input is read once and only once, which is why `--sdp - --sdp
/// -` is refused by the emptiness check rather than silently joining the
/// same stream twice — the second read gets nothing.
fn read_sdp_argument(path: &Path) -> Result<SdpInput, String> {
    if path != Path::new("-") {
        return SdpInput::from_file(path);
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
        .map_err(|e| format!("reading the SDP from standard input: {e}"))?;
    if text.trim().is_empty() {
        return Err(
            "nothing arrived on standard input — pipe the SDP text in, or give a file".to_string(),
        );
    }
    Ok(SdpInput {
        what: "the SDP on standard input".to_string(),
        text,
        name: None,
    })
}

/// The saved streams, one per line with where they live — enough for a
/// `--stream` argument and for finding the file to edit.
fn list_saved_streams(library: &lunalux_config::StreamLibrary) -> String {
    let streams = library.list();
    if streams.is_empty() {
        return format!(
            "no streams saved on this machine (they would live in {})\n",
            library.directory().display()
        );
    }
    let mut out = format!("{}:\n", library.directory().display());
    for stream in streams {
        out.push_str(&format!("  {}\n", stream.name));
    }
    out
}

fn list_capture_streams(path: &PathBuf) -> Result<(), String> {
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
