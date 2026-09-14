//! `lunalux-multiview` — N received ST 2110 streams, a layout, one window.
//!
//! ```text
//!   lunalux-multiview --sdp a.sdp --sdp b.sdp --sdp c.sdp
//!                                        three streams in a 2x2, fourth tile empty
//!   lunalux-multiview --layout 3x3 --sdp a.sdp        a nine-tile wall, one fed
//!   lunalux-multiview --layout studio.lmv             the tiles a file names
//!   lunalux-multiview --tile pgm=a.sdp --tile cam1=b.sdp --layout studio.lmv
//!                                        ...with streams put in named tiles
//!   lunalux-multiview --synthetic 3 --duration 45     loopback, no hardware
//!   lunalux-multiview --list-layouts                  what the presets are
//! ```
//!
//! # What this is
//!
//! The multiviewer of `goals/app-family.md`, as a walking skeleton (MV-01):
//! **N receivers → a layout → one window**, with a label on every tile and
//! an honest empty where there is no picture. Dev-tool shape for now, the
//! way `viewer-dev` was before it became `LunaLux Viewer.app`.
//!
//! Almost none of it is new code, and that is the point — the three
//! invariants it rests on were all proven before it was written:
//!
//! - **Receive-many is a library property** (invariant 3). The streams come
//!   from `lunalux_view::source::start`, which is `Engine::add_receivers`:
//!   one RX thread, one BPF tap, N flows. This tool has no receive
//!   machinery of its own and must never grow any.
//! - **Windows are composition surfaces** (invariant 4). M4-14 already drew
//!   three streams in one window; a layout is the arbitrary-rectangle
//!   version of the grid it drew them in.
//! - **Layouts are an instance setting** (ADR 0017). A custom layout is a
//!   file this tool is pointed at, not something in the machine's
//!   `config.toml`, because which pictures are on this wall is not a fact
//!   about the machine.
//!
//! # Two doors onto every tile
//!
//! A tile takes a stream either way, and both are permanent:
//!
//! - **By hand**: `--sdp` fills tiles in order, `--tile <key>=<path>` puts
//!   one in a named tile. This is how anything is debugged and how
//!   everything works when the automation is absent or is itself what is
//!   being tested.
//! - **Over NMOS**: every tile is registered as a receiver on this
//!   machine's node through the loopback registration service (ADR 0022),
//!   so a controller routes a stream onto a tile by name with nothing
//!   typed. `--no-nmos` turns that off; with no node service running the
//!   tool says so once and carries on with the manual door.
//!
//! # The re-send is not here
//!
//! Sending the composed wall back out as its own 2110 stream is MV-02. It
//! needs GPU readback and an RGB → YCbCr 4:2:2 conversion whose cost is
//! the open question C-01 exists to answer, and nothing in this tool's
//! shape has to change to gain it: the composite already happens on the
//! GPU, and a sender takes frames rather than patterns (invariant 2).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lunalux_config::Config;
use lunalux_view::app;
use lunalux_view::layout::Layout;
use lunalux_view::snapshot::Snapshot;
use lunalux_view::source::{self, SdpInput, SourceSpec};

mod tiles;

/// Synthetic streams default to 1080p60 here, unlike `viewer-dev`'s
/// deliberately odd 64x36: the question this tool is opened to answer is
/// how many *broadcast* streams a machine composes before it drops frames,
/// and a test picture nobody would ever send does not answer it.
const SYNTHETIC_SIZE: (u32, u32) = (1920, 1080);
const SYNTHETIC_FPS: u32 = 60;

/// How long to let the wall run before a `--snapshot` fires: long enough
/// for every tile to have a picture and for the rate meters to have
/// published something.
const SNAPSHOT_WARMUP: std::time::Duration = std::time::Duration::from_millis(2500);

/// LunaLux Multiviewer: several ST 2110 streams into a layout, in one
/// window.
#[derive(Parser)]
#[command(name = "lunalux-multiview", version)]
struct Cli {
    /// A preset (`2x2`, `3x3`, `4x4`, `1+5`) or the path of a layout file.
    /// `--list-layouts` prints the presets and the file format.
    #[arg(long, value_name = "PRESET|PATH", default_value = "2x2")]
    layout: String,

    /// Print the layout presets and the custom-layout file format, and
    /// exit.
    #[arg(long)]
    list_layouts: bool,

    /// SDP files describing streams to show, filling the layout's tiles in
    /// order. Repeat for several: they share one receive thread and one
    /// capture tap, which is the whole reason a multiviewer is one process.
    #[arg(long, value_name = "PATH")]
    sdp: Vec<PathBuf>,

    /// Put one stream in a named tile: `--tile pgm=camera1.sdp`. Mixes
    /// freely with `--sdp`, which fills whatever tiles are left.
    #[arg(long, value_name = "KEY=PATH")]
    tile: Vec<String>,

    /// Generate this many test streams on loopback and receive them — the
    /// live path with no hardware, and how the envelope is measured.
    #[arg(long, value_name = "N")]
    synthetic: Option<usize>,

    /// Geometry of the synthetic streams, as `WIDTHxHEIGHT`.
    #[arg(long, value_name = "WxH")]
    synthetic_size: Option<String>,

    /// Frame rate of the synthetic streams.
    #[arg(long, value_name = "FPS", default_value_t = SYNTHETIC_FPS)]
    synthetic_fps: u32,

    /// Close on our own after this many seconds, printing the counters —
    /// which is what makes a run a repeatable measurement. The project caps
    /// agent-run measurements at 45 s.
    #[arg(long, value_name = "SECONDS")]
    duration: Option<f64>,

    /// Write what the window is showing to a PNG, once there is something
    /// in it.
    #[arg(long, value_name = "PATH")]
    snapshot: Option<PathBuf>,

    /// How long to wait before the snapshot fires.
    #[arg(long, value_name = "SECONDS")]
    snapshot_after: Option<f64>,

    /// Do not advertise the tiles over NMOS. The manual door is unaffected.
    #[arg(long)]
    no_nmos: bool,

    /// Port the machine's node registration service answers on.
    ///
    /// That is **LunaLux Bench's page port**, not the NMOS node's: ADR
    /// 0022 put the registration service on the host's existing loopback
    /// server, and Bench is the host today. Defaults to the settings
    /// file's `[bench] port`, which is where the OBS source looks too.
    #[arg(long, value_name = "PORT")]
    node_service_port: Option<u16>,

    /// Interface to join multicast on, overriding the settings file.
    #[arg(long, value_name = "NAME")]
    iface: Option<String>,

    /// Settings file to read instead of this machine's own.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Exit as soon as this pid is gone (P-03), so a wall never outlives
    /// whatever launched it. Not meant to be typed by hand.
    #[arg(long, value_name = "PID", hide = true)]
    watch_parent: Option<u32>,

    /// Write this run's counters and transitions to a JSON Lines file
    /// (L-01). With no path, one is named inside the results folder.
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    log: Option<Option<PathBuf>>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(parent_pid) = cli.watch_parent {
        lunalux_view::parent_watch::watch(parent_pid);
    }
    let outcome = run(cli);
    if let Err(message) = &outcome {
        if lunalux_log::is_on() {
            lunalux_log::event("failed").message(message.clone()).emit();
        }
    }
    lunalux_log::stop();
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lunalux-multiview: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if cli.list_layouts {
        print!("{}", layout_help());
        return Ok(());
    }

    // Read, never written: this is a developer's tool and should not leave
    // a settings file behind (ADR 0017 — only an app the user launched
    // deliberately may create one).
    let settings = Config::open(cli.config.as_deref()).map_err(|e| e.to_string())?;
    for warning in &settings.warnings {
        lunalux_log::say!("lunalux-multiview: {} — {warning}", settings.path.display());
    }

    let layout = resolve_layout(&cli.layout)?;
    let iface = settings.config.interface(cli.iface.as_deref());
    let wall = tiles::Wall::new(layout, iface.clone());
    let filled = initial_tiles(&cli, &wall)?;

    if let Some(dest) = &cli.log {
        start_log(dest.as_deref(), &settings, &wall, &filled);
    }

    let (specs, composition) = wall.compose(&filled)?;
    let sources = source::start(&specs)?;
    for stream in sources.streams() {
        lunalux_log::say!("lunalux-multiview: {}", stream.description());
    }

    // The tiles go on the machine's node before the window opens, so a
    // controller can route to a wall that is still starting up rather than
    // finding nothing there for the first second of its life.
    let node = (!cli.no_nmos).then(|| {
        tiles::Node::attach(
            wall.clone(),
            settings.config.bench_port(cli.node_service_port),
            filled.clone(),
        )
    });

    let duration = cli
        .duration
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)));
    let warmup = cli
        .snapshot_after
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)))
        .unwrap_or(SNAPSHOT_WARMUP);

    let report = app::run(
        sources,
        app::RunOptions {
            duration,
            snapshot: cli.snapshot.clone().map(|path| Snapshot::new(path, warmup)),
            who: app::WindowIdentity {
                identity: node.as_ref().and_then(|node| node.identity()),
                iface,
            },
            composition: Some(composition),
            title: Some(wall.title()),
            on_start: node.as_ref().map(|node| {
                let to_patch_thread = node.patcher_sender();
                Box::new(move |patcher| {
                    let _ = to_patch_thread.send(patcher);
                }) as Box<dyn FnOnce(app::Patcher) + Send>
            }),
            ..Default::default()
        },
    )?;

    // Dropped before the report is printed, so the tiles have come off
    // the machine's node by the time this process says it is finished.
    drop(node);
    report_run(&report);
    Ok(())
}

/// A preset by name, or a file by path.
///
/// A name that is neither is refused with the list of presets rather than
/// treated as a path that happens not to exist, because `--layout 2x3` is
/// a typo and `--layout studio.lmv` is a missing file, and those are
/// different things to be told.
fn resolve_layout(what: &str) -> Result<Layout, String> {
    if let Some(preset) = Layout::preset(what) {
        return Ok(preset);
    }
    let path = std::path::Path::new(what);
    if !path.exists() && !what.contains(['/', '.']) {
        return Err(format!(
            "`{what}` is not a layout preset and not a file. The presets are {}; \
             anything else is the path of a layout file (--list-layouts shows the format).",
            Layout::preset_names().join(", ")
        ));
    }
    Layout::read(path).map_err(|e| e.to_string())
}

/// Which tile each `--tile` and `--sdp` flag fills.
///
/// `--tile` is placed first, because it named where it wanted to go;
/// `--sdp` then fills whatever is left, in layout order.
fn initial_tiles(cli: &Cli, wall: &tiles::Wall) -> Result<Vec<Option<tiles::Tenant>>, String> {
    let mut filled: Vec<Option<tiles::Tenant>> = vec![None; wall.layout().len()];

    for assignment in &cli.tile {
        let (key, path) = assignment.split_once('=').ok_or_else(|| {
            format!("--tile wants `key=path`, and `{assignment}` has no `=` in it")
        })?;
        let index = wall.layout().index_of(key).ok_or_else(|| {
            format!(
                "this layout has no tile called `{key}`. It has: {}",
                wall.tile_keys().join(", ")
            )
        })?;
        if filled[index].is_some() {
            return Err(format!("two streams were given for tile `{key}`"));
        }
        filled[index] = Some(tiles::Tenant::by_hand(live_spec(
            SdpInput::from_file(std::path::Path::new(path))?,
            cli,
        )));
    }

    // Collected up front rather than as a live filter, so that filling a
    // tile does not change what is still free underneath the iterator.
    let mut free = filled
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.is_none())
        .map(|(index, _)| index)
        .collect::<Vec<_>>()
        .into_iter();
    for path in &cli.sdp {
        let index = free.next().ok_or_else(|| {
            format!(
                "more streams than tiles: this layout has {} of them, and --tile has already \
                 claimed some",
                wall.layout().len()
            )
        })?;
        filled[index] = Some(tiles::Tenant::by_hand(live_spec(
            SdpInput::from_file(path)?,
            cli,
        )));
    }

    if let Some(count) = cli.synthetic {
        let (width, height) = match &cli.synthetic_size {
            Some(text) => parse_geometry(text)?,
            None => SYNTHETIC_SIZE,
        };
        for _ in 0..count {
            let index = free.next().ok_or_else(|| {
                format!(
                    "--synthetic {count} wants more tiles than this layout has ({})",
                    wall.layout().len()
                )
            })?;
            filled[index] = Some(tiles::Tenant::by_hand(SourceSpec::Synthetic {
                width,
                height,
                fps: cli.synthetic_fps,
                drift_ppm: 0.0,
            }));
        }
    }

    if filled.iter().all(Option::is_none) && cli.no_nmos {
        return Err(
            "nothing to show and nothing that could route anything here: give --sdp, --tile or \
             --synthetic, or drop --no-nmos so a controller can fill the tiles"
                .to_string(),
        );
    }
    Ok(filled)
}

fn live_spec(sdp: SdpInput, cli: &Cli) -> SourceSpec {
    SourceSpec::Live {
        sdp: Some(sdp),
        addr: None,
        port: None,
        width: None,
        height: None,
        payload_type: None,
        iface: cli.iface.clone(),
    }
}

fn parse_geometry(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("`{text}` should be a geometry like 1920x1080"))?;
    match (w.trim().parse(), h.trim().parse()) {
        (Ok(w), Ok(h)) => Ok((w, h)),
        _ => Err(format!("`{text}` should be a geometry like 1920x1080")),
    }
}

fn start_log(
    dest: Option<&std::path::Path>,
    settings: &lunalux_config::Loaded,
    wall: &tiles::Wall,
    filled: &[Option<tiles::Tenant>],
) {
    let results = settings.config.results_dir(None);
    let mut options = lunalux_log::LogOptions::new(
        lunalux_log::log_dir(&results),
        "multiview",
        lunalux_log::BUILD,
    )
    .at(dest.map(std::path::Path::to_path_buf))
    .setting("results", results.display().to_string())
    .setting("settings_file", settings.path.display().to_string())
    .setting("layout", wall.title())
    .setting("tiles", wall.layout().len().to_string());
    for (tile, spec) in wall.layout().tiles().iter().zip(filled) {
        options = options.setting(
            format!("tile_{}", tile.key()),
            match spec {
                Some(tenant) => tenant.describe(),
                None => "empty".to_string(),
            },
        );
    }
    lunalux_log::start_or_say(options);
}

/// What the run measured, per stream — the envelope question's answer.
fn report_run(report: &app::RunReport) {
    for stream in &report.streams {
        let stats = &stream.session;
        lunalux_log::say!(
            "lunalux-multiview: [{}] {} frames ok, {} damaged, {} dropped ({} consumer, \
             {} no buffer); {} packets placed, {} lost in {} events; rx {} packets, {} drops, \
             {} kernel-tap drops",
            stream.label,
            stats.frames_completed,
            stats.frames_damaged,
            stats.frames_dropped(),
            stats.frames_dropped_consumer,
            stats.frames_dropped_no_buffer,
            stats.packets_placed,
            stats.packets_lost,
            stats.loss_events,
            stats.rx.packets,
            stats.rx.drops(),
            stats.rx.drops_bpf_kernel,
        );
        // The composition side of the bill: what this stream cost to put on
        // the GPU, and what the pacer had to do about the clocks. Together
        // these are the envelope — the point where `frames_repeated` and
        // `frames_dropped_consumer` start climbing is where the machine ran
        // out, and which of them climbs says whether it ran out of GPU or
        // of receive.
        lunalux_log::say!(
            "lunalux-multiview: [{}] shown {} / repeated {} / skipped {}; upload {} over {} frames",
            stream.label,
            stream.pacing.frames_shown,
            stream.pacing.frames_repeated,
            stream.pacing.frames_skipped_pacing,
            app::upload_line(stream.upload),
            stream.upload.frames,
        );
    }
}

fn layout_help() -> String {
    format!(
        "Presets: {}\n\
         \n\
         A custom layout is a text file. One tile per line:\n\
         \n\
         \x20   tile <x> <y> <w> <h> <key> [label...]\n\
         \n\
         x, y, w and h are fractions of the window, so 0 0 0.5 1 is the left\n\
         half of it. The key is one word and is what a controller routes to —\n\
         keep it and the tile keeps its identity, change it and it is a new\n\
         tile. The label is the rest of the line, may contain spaces, and\n\
         defaults to the key; renaming it moves the name without moving the\n\
         identity. `name <text>` names the layout, `#` starts a comment.\n\
         \n\
         \x20   # one large tile with three small ones down the right\n\
         \x20   name Studio A\n\
         \n\
         \x20   tile 0      0      0.75  1       pgm   Programme\n\
         \x20   tile 0.75   0      0.25  0.3333  cam1  Camera 1\n\
         \x20   tile 0.75   0.3333 0.25  0.3333  cam2  Camera 2\n\
         \x20   tile 0.75   0.6666 0.25  0.3334  cam3  Camera 3\n",
        Layout::preset_names().join(", "),
    )
}
