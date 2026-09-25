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
//!   lunalux-multiview --layout latency-pair --tile raw=a.sdp --tile coded=b.sdp
//!                                        raw beside compressed (LAT-01)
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
//!   from `lunalux_view::source::start_growable`, which is
//!   `Engine::add_receivers_growable`:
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
//! # The re-send (MV-02)
//!
//! `--resend` makes the wall its own **ST 2110-22** stream, compressed by
//! a codec plugin, advertised on this machine's node and started and
//! stopped over IS-05 like any other sender.
//!
//! What MV-01 predicted it would need — GPU readback and an RGB → YCbCr
//! conversion — is not what it needed, and the difference is the whole
//! compression arc's payoff. The compositor emits **4:4:4 10-bit planar
//! directly into IOSurfaces** (a GPU compositor emits whatever format it
//! is asked for), the codec is configured 4:4:4 (ADR 0026 decision 4), so
//! `codec-plugin.md`'s surface rule engages and the plugin encodes the
//! very memory the compositor wrote. **No readback, no conversion, no
//! staging and no pgroups anywhere on the path** — and the tool refuses to
//! start a re-send that would stage rather than run one quietly.
//!
//! The wall's raster is its own (`--resend-size`), not the window's, so
//! resizing the window does not disturb the stream.
//!
//! # The wall's words (MV-04), and why the window differs from the wire
//!
//! The re-send carries each tile's **label**, and `NO SIGNAL` where
//! nothing is feeding one, burnt into the picture — UMD text is most of
//! what makes a wall useful to an operator, and `--resend-labels off`
//! turns it back into MV-02's bare picture for a downstream that burns in
//! its own.
//!
//! The text on the wire is **not** the text in the window, and that is
//! deliberate rather than a bug to file. The window's labels are egui's:
//! anti-aliased, styled, laid out in RGBA8 in *window* coordinates, and
//! free to move when somebody drags a corner. The wire's are a 5x7 bitmap
//! font rasterised straight into the Y/Cb/Cr planes at the wall's own
//! fixed raster, because this path keeps 10 bits end to end and a detour
//! through the window's RGBA8 would spend them. Same words, two
//! rasterisers, two sets of constraints — see `lunalux_view::labels`.
//!
//! ```text
//!   lunalux-multiview --synthetic 3 --resend --resend-dest 239.20.2.1:20000
//!   lunalux-multiview --sdp a.sdp --resend --codec pyrowave --codec-dir /tmp/codecs
//! ```
//!
//! # The wall for everyone else (MV-06)
//!
//! The compressed re-send is LunaLux-to-LunaLux: watching it needs the
//! same codec plugin at the far end, which a Blackmagic converter or a
//! third-party 2110-20 receiver does not have. `--resend20` adds the
//! **uncompressed ST 2110-20** wall beside it — same picture, same labels,
//! no codec anywhere — so anything that can receive 2110-20 can watch it.
//!
//! ```text
//!   lunalux-multiview --synthetic 3 --resend20 --resend20-dest 239.20.2.2:20002
//!   lunalux-multiview --sdp a.sdp --resend --resend20      # both at once
//! ```
//!
//! It is a **second, independent sender**: its own NMOS key and label, its
//! own IS-05 enable, its own destination. Both re-sends can run at once
//! and either can run alone.
//!
//! **Off by default, because it costs real CPU.** ST 2110-20 carries
//! packed pixel groups, so the composed wall is read back from the GPU,
//! down-sampled 4:4:4 → 4:2:2 (taking the left-sited even columns, the
//! exact inverse C-01 proved) and packed — around 4.5 ms a frame at 1080p,
//! on a worker thread of its own so the window never pays it. The
//! compressed re-send stays the primary output and its no-staging claim is
//! untouched: these are two senders, not one path with a flag.
//!
//! Audio is deliberately not here; it has its own brief waiting.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lunalux_config::Config;
use lunalux_view::app;
use lunalux_view::layout::Layout;
use lunalux_view::snapshot::Snapshot;
use lunalux_view::source::{self, SdpInput, SourceSpec};

mod nmos_sender;
mod resend;
mod resend20;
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
    /// A preset (`2x2`, `3x3`, `4x4`, `1+5`, `latency-pair`) or the path of
    /// a layout file. `--list-layouts` prints the presets and the file
    /// format.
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

    /// Open the wall filling the monitor it lands on, borderless — the
    /// operator wall on a screen of its own. It takes the display's current
    /// mode rather than changing it, so a 60 fps stream on a 30 Hz display
    /// still shows every second frame; if that happens on a monitor that
    /// should do 60, suspect the cable first (LX-05 found a DisplayPort
    /// cable, not the panel, holding one to 30).
    #[arg(long)]
    fullscreen: bool,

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

    // ---------------------------------------------------------------
    // MV-02: the wall as its own stream.
    //
    // Every flag in this block is prefixed `--resend-` so that it cannot
    // collide with the patch side's, which MV-03 owns and which is being
    // written beside this.
    // ---------------------------------------------------------------
    /// Send the composed wall out as its own compressed ST 2110-22 stream.
    #[arg(long)]
    resend: bool,

    /// Where the re-send goes: `group:port` or `address:port`. Multicast
    /// turns loopback on, so a receiver on this machine can see it.
    #[arg(long, value_name = "ADDR:PORT", default_value = "239.20.2.1:20000")]
    resend_dest: String,

    /// The raster the wall is composed and sent at. Independent of the
    /// window: a 2110 flow's raster does not change because somebody
    /// dragged a corner.
    #[arg(long, value_name = "WxH", default_value = "1920x1080")]
    resend_size: String,

    /// The re-send's frame rate.
    #[arg(long, value_name = "FPS", default_value_t = 60)]
    resend_fps: u32,

    /// Target bits per pixel for the codec. C-01 measured generator
    /// content transparent at 0.4–1.1 and camera content usable at 4–6.
    #[arg(long, value_name = "BPP", default_value_t = 4.0)]
    resend_bpp: f64,

    /// Interface to send the wall from, overriding `--iface` and the
    /// settings file. A multiviewer whose inputs and output are on
    /// different networks is an ordinary topology, not a fault.
    #[arg(long, value_name = "NAME")]
    resend_iface: Option<String>,

    /// The key the node remembers this sender by. Keep it and the sender
    /// keeps its NMOS identity across restarts; change it and it is a new
    /// sender (ADR 0022).
    #[arg(long, value_name = "KEY", default_value = "wall")]
    resend_key: String,

    /// What a controller calls the re-send.
    #[arg(long, value_name = "LABEL", default_value = "multiview.PGM")]
    resend_label: String,

    /// Do not advertise the re-send over NMOS. It still sends where
    /// `--resend-dest` says — the manual path is permanent.
    #[arg(long)]
    no_resend_nmos: bool,

    /// Start with the transmission off, waiting for a controller to
    /// enable it over IS-05.
    #[arg(long)]
    resend_idle: bool,

    /// Burn each tile's name — and `NO SIGNAL` where nothing is feeding
    /// one — into the re-sent picture (MV-04).
    ///
    /// **On, because a multiviewer output without UMD text is
    /// unfinished**; the bare wall is the special case, for a downstream
    /// that burns in its own text. The window's labels are egui's and are
    /// unaffected either way: the window and the wire are allowed to
    /// differ, and here they do.
    #[arg(long, value_name = "on|off", default_value_t = true,
          action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend_labels: bool,

    /// Which codec to compress the wall with, by id or media subtype.
    #[arg(long, value_name = "ID", default_value = "pyrowave")]
    codec: String,

    /// Where to look for codec plugins, instead of
    /// `~/Library/Application Support/LunaLux/codecs`.
    #[arg(long, value_name = "DIR")]
    codec_dir: Option<PathBuf>,

    /// Write the re-send's SDP here, so a second process can receive it
    /// with nothing typed. `-` writes it to stdout.
    #[arg(long, value_name = "PATH")]
    resend_sdp: Option<PathBuf>,

    // ---------------------------------------------------------------
    // MV-06: the same wall, uncompressed, for receivers with no codec.
    //
    // Every flag mirrors the `--resend-` block above with a `20` in it,
    // because they configure the same wall through a different sender —
    // and they are separate flags rather than a mode because both senders
    // can run at once.
    // ---------------------------------------------------------------
    /// Also send the composed wall as an **uncompressed ST 2110-20**
    /// stream, which any -20 receiver can watch with no codec anywhere.
    ///
    /// Off by default: it costs about 4.5 ms of CPU a frame at 1080p
    /// (readback, 4:4:4 → 4:2:2, pack), where the compressed re-send costs
    /// none. The compressed wall stays the primary output.
    #[arg(long)]
    resend20: bool,

    /// Where the uncompressed re-send goes: `group:port` or
    /// `address:port`. Multicast turns loopback on, so a receiver on this
    /// machine can see it.
    #[arg(long, value_name = "ADDR:PORT", default_value = "239.20.2.2:20002")]
    resend20_dest: String,

    /// The raster the uncompressed wall is composed and sent at.
    #[arg(long, value_name = "WxH", default_value = "1920x1080")]
    resend20_size: String,

    /// The uncompressed re-send's frame rate.
    #[arg(long, value_name = "FPS", default_value_t = 60)]
    resend20_fps: u32,

    /// Interface to send the uncompressed wall from, overriding `--iface`
    /// and the settings file.
    #[arg(long, value_name = "NAME")]
    resend20_iface: Option<String>,

    /// The key the node remembers this sender by. Distinct from
    /// `--resend-key`, or the two registrations would be one (ADR 0022).
    #[arg(long, value_name = "KEY", default_value = "wall20")]
    resend20_key: String,

    /// What a controller calls the uncompressed re-send.
    #[arg(long, value_name = "LABEL", default_value = "multiview.PGM raw")]
    resend20_label: String,

    /// Do not advertise the uncompressed re-send over NMOS. It still sends
    /// where `--resend20-dest` says — the manual path is permanent.
    #[arg(long)]
    no_resend20_nmos: bool,

    /// Start with the uncompressed transmission off, waiting for a
    /// controller to enable it over IS-05.
    #[arg(long)]
    resend20_idle: bool,

    /// Burn each tile's name — and `NO SIGNAL` where nothing is feeding
    /// one — into the uncompressed picture (MV-04).
    #[arg(long, value_name = "on|off", default_value_t = true,
          action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend20_labels: bool,

    /// Write the uncompressed re-send's SDP here, so a plain -20 receiver
    /// can be pointed at it with nothing typed. `-` writes it to stdout.
    #[arg(long, value_name = "PATH")]
    resend20_sdp: Option<PathBuf>,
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
    let wall = tiles::Wall::new(layout, iface.clone(), cli.codec_dir.clone());
    let filled = initial_tiles(&cli, &wall)?;

    if let Some(dest) = &cli.log {
        start_log(dest.as_deref(), &settings, &wall, &filled);
    }

    let (specs, composition) = wall.compose(&filled)?;
    // **Room for every tile the layout has** (MV-03): the wall is routed
    // to while it is running, and each patch joins a flow onto this one
    // RX thread rather than building a second engine. Sized from the
    // layout rather than from the tiles filled today, because a wall
    // opens on two and gets routed to on nine.
    // The interface goes with the headroom (RX-01): a wall opened with
    // every tile empty — `--layout` and no `--sdp`, waiting for a
    // controller — has no socket to say which interface its tap belongs
    // to, and this is the answer it does know about itself. Without it
    // such a wall opened no tap at all and refused the first stream
    // routed to it, which is the one thing it exists to accept.
    let sources = source::start_growable(&specs, wall.layout().len(), iface.as_deref())?;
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

    // Started before the window, so that a codec that is missing or a
    // socket that will not open is a sentence on the terminal rather than
    // a window that opens and quietly sends nothing.
    let resend = match cli.resend {
        true => Some(start_resend(&cli, &settings)?),
        false => None,
    };
    // The same, for the wall anything can watch. Started after the
    // compressed one so that a run asking for both reports its senders in
    // the order the flags read.
    let resend20 = match cli.resend20 {
        true => Some(start_resend20(&cli, &settings)?),
        false => None,
    };

    let report = app::run(
        sources,
        app::RunOptions {
            duration,
            snapshot: cli.snapshot.clone().map(|path| Snapshot::new(path, warmup)),
            who: app::WindowIdentity {
                identity: node
                    .as_ref()
                    .and_then(|node| node.identity())
                    .or_else(|| resend.as_ref().and_then(resend::Resend::identity))
                    .or_else(|| resend20.as_ref().and_then(resend20::ReSend20::identity)),
                iface,
            },
            composition: Some(composition),
            title: Some(wall.title()),
            app_id: Some(app::MULTIVIEW_APP_ID.to_string()),
            fullscreen: cli.fullscreen,
            on_start: node.as_ref().map(|node| {
                let to_patch_thread = node.patcher_sender();
                Box::new(move |patcher| {
                    let _ = to_patch_thread.send(patcher);
                }) as Box<dyn FnOnce(app::Patcher) + Send>
            }),
            // One sink per re-send asked for, in flag order. Each is
            // composed into separately — they own different frames — and a
            // run with neither composes nothing at all.
            walls: resend
                .as_ref()
                .map(resend::Resend::sink)
                .into_iter()
                .chain(resend20.as_ref().map(resend20::ReSend20::sink))
                .collect(),
            ..Default::default()
        },
    )?;

    // Dropped before the report is printed, so the tiles have come off
    // the machine's node by the time this process says it is finished.
    drop(node);
    report_run(&report);
    if let Some(resend) = &resend {
        report_resend(resend);
    }
    if let Some(resend20) = &resend20 {
        report_resend20(resend20);
    }
    // Dropped after their numbers are printed, and before the process
    // ends, so the senders come off the node rather than waiting for their
    // leases.
    drop(resend);
    drop(resend20);
    Ok(())
}

/// Configure the wall's own sender from the command line, and start it.
fn start_resend(cli: &Cli, settings: &lunalux_config::Loaded) -> Result<resend::Resend, String> {
    let (width, height) = parse_geometry(&cli.resend_size)?;
    let destination = cli
        .resend_dest
        .parse::<std::net::SocketAddrV4>()
        .map_err(|_| {
            format!(
                "`{}` should be a destination like 239.20.2.1:20000",
                cli.resend_dest
            )
        })?;
    if cli.resend_bpp <= 0.0 {
        return Err(format!(
            "--resend-bpp {} is not a bit rate; C-01 measured generator content transparent at              0.4–1.1 and camera content usable at 4–6",
            cli.resend_bpp
        ));
    }

    let resend = resend::Resend::start(&resend::ReSendOptions {
        destination,
        // `--resend-iface` first: a multiviewer whose inputs arrive on one
        // network and whose output leaves on another is an ordinary
        // topology, and nothing here should force them together.
        interface: cli
            .resend_iface
            .clone()
            .or_else(|| settings.config.interface(cli.iface.as_deref())),
        width,
        height,
        fps: cli.resend_fps.max(1),
        bpp_x1000: (cli.resend_bpp * 1000.0).round() as u32,
        codec_dir: cli.codec_dir.clone(),
        codec: cli.codec.clone(),
        key: cli.resend_key.clone(),
        label: cli.resend_label.clone(),
        labels: cli.resend_labels,
        no_nmos: cli.no_resend_nmos,
        node_service_port: settings.config.bench_port(cli.node_service_port),
        start_enabled: !cli.resend_idle,
    })?;

    if let Some(path) = &cli.resend_sdp {
        let sdp = resend.sdp();
        if path.as_os_str() == "-" {
            println!("{sdp}");
        } else {
            std::fs::write(path, &sdp).map_err(|e| format!("writing {}: {e}", path.display()))?;
            lunalux_log::say!("lunalux-multiview: wrote {}", path.display());
        }
    }
    Ok(resend)
}

/// Configure the wall's uncompressed sender from the command line, and
/// start it.
fn start_resend20(
    cli: &Cli,
    settings: &lunalux_config::Loaded,
) -> Result<resend20::ReSend20, String> {
    let (width, height) = parse_geometry(&cli.resend20_size)?;
    let destination = cli
        .resend20_dest
        .parse::<std::net::SocketAddrV4>()
        .map_err(|_| {
            format!(
                "`{}` should be a destination like 239.20.2.2:20002",
                cli.resend20_dest
            )
        })?;
    // Two senders on one address and port would interleave two pictures
    // into one flow, and the far end would see a wall tearing between
    // compressed and raw. Caught here, by name, rather than at a
    // receiver's confusion.
    if cli.resend && cli.resend_dest == cli.resend20_dest {
        return Err(format!(
            "--resend and --resend20 are both sending to {}, and they are two different streams. \
             Give the uncompressed wall its own destination.",
            cli.resend20_dest
        ));
    }

    let resend20 = resend20::ReSend20::start(&resend20::ReSend20Options {
        destination,
        // `--resend20-iface` first, for the reason `--resend-iface` exists:
        // a multiviewer whose inputs arrive on one network and whose
        // outputs leave on another is an ordinary topology.
        interface: cli
            .resend20_iface
            .clone()
            .or_else(|| settings.config.interface(cli.iface.as_deref())),
        width,
        height,
        fps: cli.resend20_fps.max(1),
        key: cli.resend20_key.clone(),
        label: cli.resend20_label.clone(),
        labels: cli.resend20_labels,
        no_nmos: cli.no_resend20_nmos,
        node_service_port: settings.config.bench_port(cli.node_service_port),
        start_enabled: !cli.resend20_idle,
    })?;

    if let Some(path) = &cli.resend20_sdp {
        let sdp = resend20.sdp();
        if path.as_os_str() == "-" {
            println!("{sdp}");
        } else {
            std::fs::write(path, &sdp).map_err(|e| format!("writing {}: {e}", path.display()))?;
            lunalux_log::say!("lunalux-multiview: wrote {}", path.display());
        }
    }
    Ok(resend20)
}

/// What the uncompressed re-send did — what left on the wire, and **the
/// per-frame budget this brief exists to be able to print**.
fn report_resend20(resend20: &resend20::ReSend20) {
    let stats = resend20.stats();
    lunalux_log::say!(
        "lunalux-multiview: -20 re-send — {}",
        resend20.compose().line()
    );
    // The three passes apart, for the reason C-05 reported unpack apart
    // from encode: they are different work with different fixes, and a
    // single number would hide which one a slow machine is losing to.
    lunalux_log::say!(
        "lunalux-multiview: -20 re-send — {}",
        resend20.budget().line()
    );
    lunalux_log::say!(
        "lunalux-multiview: -20 re-send — {} frames sent, {} packets, {} frames submitted by the \
         window, {} dropped by the queue, {} slots the producer missed",
        stats.frames_sent,
        stats.packets_queued,
        resend20.submitted(),
        stats.frames_dropped_queue_full,
        stats.slots_skipped,
    );
}

/// What the re-send did — the C-01 panel for this sender, plus the one
/// number this brief exists to be able to print.
fn report_resend(resend: &resend::Resend) {
    let stats = resend.stats();
    // **The per-frame bill, in its two halves.** Compose is the wall being
    // drawn into the codec's own surfaces; encode is the codec. They are
    // reported apart for the reason C-05 reported the unpack pass apart
    // from encode: an operator comparing codecs must not be charged this
    // engine's compositor against the codec's work.
    lunalux_log::say!("lunalux-multiview: re-send — {}", resend.compose().line());
    lunalux_log::say!(
        "lunalux-multiview: re-send — {} frames sent, {} packets, {} coded bits ({} bits/frame, \
         {} packets/frame); encode {:.3} ms mean / {:.3} worst",
        stats.frames_sent,
        stats.packets_queued,
        stats.coded_bytes * 8,
        stats.bits_per_frame(),
        stats.packets_per_frame(),
        stats.encode.mean_ms(),
        stats.encode.worst_ms(),
    );
    // **The claim, printed rather than implied.** `unpack ms` is the
    // ruling-8 pgroup pass a *packed* producer pays; a wall composed
    // planar never runs it, so a zero here is the run saying it took the
    // surface path. A non-zero would mean frames arrived packed after
    // all, which is the failure this line exists to make visible.
    lunalux_log::say!(
        "lunalux-multiview: re-send — surface path taken: {}; unpack {:.3} ms (zero means no \
         conversion happened anywhere); {} frames submitted by the window, {} dropped by the \
         queue, {} refused by the encoder",
        if stats.stage_is_surface { "yes" } else { "NO" },
        stats.unpack.mean_ms(),
        resend.submitted(),
        stats.frames_dropped_queue_full,
        stats.frames_dropped_encode,
    );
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

    // An empty wall is a legal thing to open — a fresh multiviewer waiting
    // to be routed to, and since MV-02 one that is re-sending the honest
    // empty picture while it waits. What is *not* legal is an empty wall
    // with no way for anything to ever arrive in it and no output either:
    // that is a window that can only ever be black, which is a typo rather
    // than an intention.
    if filled.iter().all(Option::is_none) && cli.no_nmos && !cli.resend && !cli.resend20 {
        return Err(
            "nothing to show, nothing that could route anything here, and nothing being sent \
             out: give --sdp, --tile or --synthetic, drop --no-nmos so a controller can fill \
             the tiles, or add --resend or --resend20 if an empty wall is the output you meant"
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
        // A tile shows whatever it is pointed at, compressed or not: the
        // SDP says which, and the codec directory is where a decoder is
        // looked for if it turns out to need one (MV-02).
        codec_dir: cli.codec_dir.clone(),
    }
}

/// `on`/`off` as clap's value parser wants it.
///
/// Spelled rather than left as a bare `--resend-labels` switch because the
/// default is *on*: a bare switch can only ever turn something on, and the
/// flag an operator actually reaches for here is the one that turns text
/// off. `true`/`false` and `yes`/`no` are accepted too — nobody should
/// have to remember which spelling this tool chose.
fn on_or_off(text: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        other => Err(format!("expected `on` or `off`, not `{other}`")),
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
