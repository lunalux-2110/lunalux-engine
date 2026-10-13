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
//!                                        raw beside compressed (LAT-01),
//!                                        raw − compressed beneath (MV-12)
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
//! # The wall's words: the same on the window and on the wire (MV-09)
//!
//! Every tile carries a **UMD** — the routed source in big type
//! (`the-brain · Pattern 1`), the tile's own name small above it, and just
//! the tile's name when nothing is routed — with `NO SIGNAL` across a
//! tile with no picture. UMD text is most of what makes a wall useful to
//! an operator, and `--resend-labels off` takes it off one output for a
//! downstream that burns in its own.
//!
//! **The wire carries exactly what the window shows**: the same words,
//! laid out by the same painter in the same font, at the same share of
//! each tile. MV-04 had two rasterisers — egui for the window, a 5x7
//! bitmap for the wire — and the owner's SDI monitor showed the
//! difference. See `lunalux_view::labels` for the one of each there is
//! now, and `compose.rs` for how the painted words reach the 10-bit
//! planes as legal Y′CbCr without costing the pictures a bit.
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
//!
//! # An application, not a command (MV-10)
//!
//! Opened with no arguments — from `LunaLux Multiview.app`, the Linux app
//! grid, or a login item — the multiviewer is a **saved wall**: it opens
//! the first saved wall that is not already open (or makes `Multiview 1`),
//! exactly as it was left — layout, names, labels, fullscreen, outputs —
//! and serves its own settings page and API:
//!
//! ```text
//!   lunalux-multiview                     the next saved wall, as it was
//!   lunalux-multiview --wall 2            wall 2 (or --wall "Studio A")
//!   lunalux-multiview --wall 1 --resend-size 1280x720
//!                                         wall 1, at 720p for this run only
//! ```
//!
//! Every setting on its page is a flag here and the other way round
//! (`resend.size` is `--resend-size`), and a flag given with `--wall` wins
//! for that run without changing what is saved. A run with the flags this
//! tool has always taken and no `--wall` is what it always was: a wall
//! built from its flags, saving nothing — with a settings page of its own
//! all the same, on a port clear of the saved walls'.
//!
//! See `saved` (where a wall lives), `control` (how a running wall is
//! changed), `page` (the page and the API), `autostart` (open at login)
//! and `console` (where the words go when there is no terminal).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser};
use lunalux_config::Config;
use lunalux_view::app;
use lunalux_view::chrome::{ChromeState, WallChrome};
use lunalux_view::layout::Layout;
use lunalux_view::snapshot::Snapshot;
use lunalux_view::source::{self, SdpInput, SourceSpec};
use serde_json::{json, Value};

mod autostart;
mod clock;
mod console;
mod control;
mod nmos_sender;
mod page;
mod resend;
mod resend20;
mod resend30;
mod saved;
mod tiles;

use saved::{Rate, Unknown, WallSettings, WallStore};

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

/// How long a termination signal waits for the wall's own quit (its window
/// closing, its outputs and tiles off the node) before ending the process
/// anyway (MV-24, Viewer's V-06 figure).
const QUIT_WITHIN: Duration = Duration::from_secs(10);

/// LunaLux Multiviewer: several ST 2110 streams into a layout, in one
/// window.
///
/// NMOS: `--no-nmos` keeps the tiles off NMOS, not the outputs. Each output
/// is advertised unless told otherwise: `--no-resend-nmos` (compressed),
/// `--no-resend20-nmos` (uncompressed), `--no-resend30-nmos` (audio).
#[derive(Parser)]
#[command(name = "lunalux-multiview", version)]
struct Cli {
    /// Open this saved wall, by number or by name (MV-10). With no
    /// arguments at all the next saved wall that is not open is opened,
    /// which is what the app icon and a login item do.
    #[arg(long, value_name = "ID|NAME")]
    wall: Option<String>,

    /// What the wall is called: its window, its page, its menu.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// A preset (`2x2`, `3x3`, `4x4`, `1+5`, `latency-pair`) or the path of
    /// a layout file. `--list-layouts` prints the presets and the file
    /// format.
    #[arg(long, value_name = "PRESET|PATH", default_value = "2x2")]
    layout: String,

    /// Draw each tile's name on it — on the window, and burnt into the
    /// outputs that carry labels.
    #[arg(long, value_name = "on|off", action = clap::ArgAction::Set, value_parser = on_or_off)]
    labels: Option<bool>,

    /// Draw the debug block on each tile: where its stream comes from, what
    /// it lost and damaged in the last ten seconds, what decoding costs.
    #[arg(long, value_name = "on|off", action = clap::ArgAction::Set, value_parser = on_or_off)]
    stats: Option<bool>,

    /// `half`: every tile processes every other frame of its stream, and
    /// the window draws half as often (MV-20) — cooler on a fanless Mac.
    /// Outputs left on the automatic rate send at 30 fps.
    #[arg(long, value_name = "full|half", value_parser = ["full", "half"])]
    rate: Option<String>,

    /// The port the wall's settings page and API are served on. Saved
    /// walls start at 7820 (wall 1) and count up; a wall opened from the
    /// command line looks from 7840.
    #[arg(long, value_name = "PORT")]
    page_port: Option<u16>,

    /// Wait this long for a saved wall that is still open to close, before
    /// giving up on it — how a wall restarting itself takes its own place.
    #[arg(long, value_name = "SECONDS", hide = true)]
    claim_wait: Option<f64>,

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
    /// freely with `--sdp`, which fills whatever tiles are left. A
    /// difference tile's inputs are its key and `/a` or `/b`: `--tile
    /// diff/a=raw.sdp --tile diff/b=coded.sdp`.
    #[arg(long, value_name = "KEY=PATH")]
    tile: Vec<String>,

    /// What a difference tile multiplies `a − b` by (MV-12): 1, 4 or 16.
    /// The wall's MENU changes it while the wall is up; this is where a
    /// script, which cannot click, starts it.
    #[arg(long, value_name = "GAIN", value_parser = ["1", "4", "16"])]
    difference_gain: Option<String>,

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

    /// Run with no window and no display (MV-14): the wall exists as its
    /// outputs and its tiles on NMOS, and is seen through its page's
    /// snapshot. What a headless machine runs — LunaLux starts each of its
    /// walls this way when it has no desktop. A wall made headless starts
    /// with the machine.
    #[arg(long)]
    headless: bool,

    /// Do not advertise the tiles over NMOS. The manual door is unaffected.
    /// The outputs are not covered: each has its own `--no-resend*-nmos`.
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
    ///
    /// No `default_missing_value`: an empty one is a path clap refuses, so
    /// a bare `--log` — what the engine passes when it logs — stopped
    /// every wall it started with exit 2 (LX-18).
    #[arg(long, value_name = "PATH", num_args = 0..=1)]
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

    /// The re-send's frame rate. Left out, it follows the wall's rate:
    /// 60, or 30 at `--rate half`.
    #[arg(long, value_name = "FPS")]
    resend_fps: Option<u32>,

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

    /// What a controller calls the re-send, after the machine's name.
    /// Unset, it is the wall's name and `PGM`: `Multiview 1 · PGM`.
    #[arg(long, value_name = "LABEL")]
    resend_label: Option<String>,

    /// Do not advertise the re-send over NMOS. It still sends where
    /// `--resend-dest` says — the manual path is permanent.
    #[arg(long)]
    no_resend_nmos: bool,

    /// Start with the transmission off, waiting for a controller to
    /// enable it over IS-05.
    #[arg(long)]
    resend_idle: bool,

    /// Burn the tiles' UMDs — and `NO SIGNAL` where nothing is feeding
    /// one — into the re-sent picture: the same words, font and places as
    /// the window's (MV-04, MV-09).
    ///
    /// **On, because a multiviewer output without UMD text is
    /// unfinished**; the bare wall is the special case, for a downstream
    /// that burns in its own text. The window's own UMDs follow the wall's
    /// Labels switch, not this.
    #[arg(long, value_name = "on|off", default_value_t = true,
          action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend_labels: bool,

    /// "Large packets (LunaLux receivers only)" on the compressed re-send:
    /// an 8000-byte payload budget (ADR 0035, TR-10). Fewer, larger
    /// packets; only LunaLux receivers on a jumbo network take them.
    #[arg(long, value_name = "on|off", action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend_large_packets: Option<bool>,

    /// Which codec to compress the wall with, by id or media subtype.
    #[arg(long, value_name = "ID", default_value = "pyrowave")]
    codec: String,

    /// Where to look for codec plugins, instead of
    /// `~/Library/Application Support/LunaLux/codecs` (Mac) or
    /// `~/.local/share/lunalux/codecs` (Linux).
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

    /// The uncompressed re-send's frame rate. Left out, it follows the
    /// wall's rate: 60, or 30 at `--rate half`.
    #[arg(long, value_name = "FPS")]
    resend20_fps: Option<u32>,

    /// Interface to send the uncompressed wall from, overriding `--iface`
    /// and the settings file.
    #[arg(long, value_name = "NAME")]
    resend20_iface: Option<String>,

    /// The key the node remembers this sender by. Distinct from
    /// `--resend-key`, or the two registrations would be one (ADR 0022).
    #[arg(long, value_name = "KEY", default_value = "wall20")]
    resend20_key: String,

    /// What a controller calls the uncompressed re-send, after the
    /// machine's name. Unset, it is `<wall name> · PGM raw`.
    #[arg(long, value_name = "LABEL")]
    resend20_label: Option<String>,

    /// Do not advertise the uncompressed re-send over NMOS. It still sends
    /// where `--resend20-dest` says — the manual path is permanent.
    #[arg(long)]
    no_resend20_nmos: bool,

    /// Start with the uncompressed transmission off, waiting for a
    /// controller to enable it over IS-05.
    #[arg(long)]
    resend20_idle: bool,

    /// Burn the tiles' UMDs — and `NO SIGNAL` where nothing is feeding
    /// one — into the uncompressed picture, as the window shows them
    /// (MV-04, MV-09).
    #[arg(long, value_name = "on|off", default_value_t = true,
          action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend20_labels: bool,

    /// "Large packets (LunaLux receivers only)" on the uncompressed
    /// re-send: an 8000-byte payload budget (ADR 0035). Fewer, larger
    /// packets; only LunaLux receivers on a jumbo network take them.
    #[arg(long, value_name = "on|off", action = clap::ArgAction::Set, value_parser = on_or_off)]
    resend20_large_packets: Option<bool>,

    /// Write the uncompressed re-send's SDP here, so a plain -20 receiver
    /// can be pointed at it with nothing typed. `-` writes it to stdout.
    #[arg(long, value_name = "PATH")]
    resend20_sdp: Option<PathBuf>,

    // ---------------------------------------------------------------
    // MV-11: the wall's sound.
    // ---------------------------------------------------------------
    /// Hear this tile's pair alone — on the speakers and on the sound
    /// output — by key: `--sound 1`, `--sound pgm`. A click on a tile, or
    /// its number, does the same while the wall is up; the page's matrix
    /// mixes any number of tiles' channels.
    #[arg(long, value_name = "KEY")]
    sound: Option<String>,

    /// Which pair of a tile's channels hearing it alone picks: 0 is 1–2,
    /// 1 is 3–4.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(0..32))]
    pair: Option<u32>,

    /// Also send the wall's sound (the mix, in stereo) as its own
    /// ST 2110-30 flow, cut from the uncompressed wall's session so
    /// Bench's audio-follow routes the two together.
    #[arg(long)]
    resend30: bool,

    /// Where the sound goes: `group:port` or `address:port`.
    #[arg(long, value_name = "ADDR:PORT", default_value = "239.20.3.1:20004")]
    resend30_dest: String,

    /// `standard` (2 channels, 1 ms — any 2110 receiver) or `sdi-embed`
    /// (16 channels, 125 µs — what a Blackmagic converter embeds on SDI).
    #[arg(long, value_name = "SHAPE", value_parser = ["standard", "sdi-embed"])]
    resend30_shape: Option<String>,

    /// Interface to send the sound from, overriding `--iface` and the
    /// settings file.
    #[arg(long, value_name = "NAME")]
    resend30_iface: Option<String>,

    /// The key the node remembers the sound sender by.
    #[arg(long, value_name = "KEY", default_value = "wall30")]
    resend30_key: String,

    /// What a controller calls the sound, after the machine's name. Unset,
    /// it is `<wall name> · PGM sound`.
    #[arg(long, value_name = "LABEL")]
    resend30_label: Option<String>,

    /// Do not advertise the sound over NMOS. It still goes where
    /// `--resend30-dest` says.
    #[arg(long)]
    no_resend30_nmos: bool,

    /// Start with the sound off, waiting for a controller to enable it.
    #[arg(long)]
    resend30_idle: bool,

    /// Write the sound's SDP here. `-` writes it to stdout.
    #[arg(long, value_name = "PATH")]
    resend30_sdp: Option<PathBuf>,
}

fn main() -> ExitCode {
    // First, while this process is still one thread (MV-24): every thread
    // started afterwards — the receive engine, the control thread, a
    // saved wall's node registration — inherits the mask, so a `SIGTERM`
    // (`systemctl stop`, a logout, the uninstaller) cannot kill the wall
    // through one of them before its own clean quit runs.
    lunalux_view::termination::hold_termination_signals();
    let matches = Cli::command().get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    if let Some(parent_pid) = cli.watch_parent {
        lunalux_view::parent_watch::watch_and_quit("lunalux-multiview", parent_pid);
    }
    let typed = typed_arguments(&matches);
    let outcome = run(cli, &typed);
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

/// Flags that say nothing about what the wall is, so giving only these
/// still opens a saved wall — `--config` above all, which is how a test
/// gets a machine of its own.
const HOUSEKEEPING: [&str; 7] = [
    "config",
    "log",
    "watch_parent",
    "claim_wait",
    "node_service_port",
    "codec_dir",
    // How the wall is shown, not what it is: a headless launch with
    // nothing else is a saved wall, as the engine starts one (MV-14).
    "headless",
];

/// Which flags were typed, as opposed to left at their defaults: a flag
/// given with `--wall` wins for that run, and a default must not.
///
/// Arguments only: clap also reports the struct's own group (`Cli`) as
/// present, and a group is not something anybody typed — counting it made
/// every launch look like one from the command line.
fn typed_arguments(matches: &clap::ArgMatches) -> Vec<String> {
    let arguments: Vec<String> = Cli::command()
        .get_arguments()
        .map(|arg| arg.get_id().as_str().to_string())
        .collect();
    matches
        .ids()
        .map(|id| id.as_str().to_string())
        .filter(|id| {
            arguments.contains(id)
                && matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
        })
        .collect()
}

/// Whether this launch opens a saved wall: `--wall`, or nothing typed but
/// housekeeping — which is what the app icon and a login item do.
fn opens_saved(wall: Option<&str>, typed: &[String]) -> bool {
    wall.is_some() || typed.iter().all(|id| HOUSEKEEPING.contains(&id.as_str()))
}

fn run(cli: Cli, typed: &[String]) -> Result<(), String> {
    if cli.list_layouts {
        print!("{}", layout_help());
        return Ok(());
    }

    // Read, never written: this file is the machine's, and a wall has no
    // business creating it (ADR 0017). A saved wall's own settings are
    // its own file, beside this one.
    let settings = Config::open(cli.config.as_deref()).map_err(|e| e.to_string())?;
    for warning in &settings.warnings {
        lunalux_log::say!("lunalux-multiview: {} — {warning}", settings.path.display());
    }

    let as_saved = opens_saved(cli.wall.as_deref(), typed);
    let given = |id: &str| typed.iter().any(|typed| typed == id);

    // Which wall, and what it is for this run.
    let (mut wall_settings, saved) = if as_saved {
        let store = WallStore::beside(&settings.path);
        let (mut on_disk, lock, created) = open_saved(&store, cli.wall.as_deref(), &cli)?;
        // A wall made on a headless machine starts with it (MV-14): there
        // is no icon there to open it from, and the engine starts the
        // walls that say so.
        if created && cli.headless {
            on_disk.open_at_login = true;
        }
        // N-29 (ADR 0037): a new wall's outputs are senders, each offered a
        // free group of the site's pool when it is made.
        if created {
            offer_groups(
                &mut on_disk,
                settings.config.bench_port(cli.node_service_port),
            );
        }
        let mut running = on_disk.clone();
        running
            .apply(&overrides(&cli, &given, true)?, Unknown::Refuse)
            .map_err(|e| format!("{e} (from the command line)"))?;
        if created {
            store.save(&on_disk)?;
        }
        (
            running,
            Some(control::Saved {
                store,
                on_disk,
                lock,
            }),
        )
    } else {
        let mut scratch = WallSettings::new(None);
        scratch
            .apply(&overrides(&cli, &|_| true, false)?, Unknown::Refuse)
            .map_err(|e| format!("{e} (from the command line)"))?;
        (scratch, None)
    };

    // No terminal — the Dock, the app grid, a login item — means no
    // window for these words either; they go to the results folder.
    let results = settings.config.results_dir(None);
    let console =
        console::to_results_when_detached(&results, wall_settings.id.as_deref().unwrap_or("cli"));
    lunalux_log::say!(
        "lunalux-multiview: {} ({})",
        wall_settings.name,
        match &saved {
            Some(saved) => format!(
                "saved in {}",
                saved
                    .store
                    .path(wall_settings.id.as_deref().unwrap_or_default())
                    .display()
            ),
            None => "opened from the command line; nothing is saved".to_string(),
        }
    );

    let layout = match &saved {
        Some(saved) => control::resolve_layout(
            &wall_settings.layout,
            Some(&saved.store),
            &wall_settings.tile_names,
            &wall_settings.tile_kinds,
        )?,
        None => {
            let mut layout = resolve_layout(&cli.layout)?;
            for (key, name) in &wall_settings.tile_names {
                layout.relabel(key, name);
            }
            control::dress_kinds(&mut layout, &wall_settings.tile_kinds);
            layout
        }
    };
    let iface = settings
        .config
        .interface(wall_settings.interface.as_deref());
    let mut wall = tiles::Wall::new(layout, iface.clone(), cli.codec_dir.clone());
    if saved.is_some() {
        wall = wall.named(
            &wall_settings.name,
            &wall_settings.key_prefix(),
            &wall_settings.label_prefix(),
        );
    } else {
        // Its window keeps the command line's title, but its tiles are
        // called for the wall it is, as a saved wall's are (N-28).
        wall = wall.labelled(&wall_settings.label_prefix());
    }
    let filled = initial_tiles(&cli, &wall, &wall_settings)?;

    if let Some(dest) = &cli.log {
        start_log(dest.as_deref(), &settings, &wall, &filled);
    }

    let (specs, composition) = wall.compose(&filled)?;
    // **Room for every tile the layout has** (MV-03): the wall is routed
    // to while it is running, and each patch joins a flow onto this one
    // RX thread rather than building a second engine. Sized from the
    // layout rather than from the tiles filled today, because a wall
    // opens on two and gets routed to on nine — and, since MV-10, from
    // the largest layout this wall may be switched to while it runs.
    // The interface goes with the headroom (RX-01): a wall opened with
    // every tile empty — `--layout` and no `--sdp`, waiting for a
    // controller — has no socket to say which interface its tap belongs
    // to, and this is the answer it does know about itself. Without it
    // such a wall opened no tap at all and refused the first stream
    // routed to it, which is the one thing it exists to accept.
    let room = wall.layout().place_count().max(ROOM_FOR_RELAYOUT);
    // MV-11: with its tiles on the node, every tile's sound is its own — a
    // receiver beside each picture, one heard at a time — so the one sound
    // a set of streams plays of itself (the first stream's own `m=audio`,
    // M5-01b's rule for a window of several) is not started. A wall opened
    // with `--no-nmos` has no tile sounds and keeps that rule.
    // **The tiles start after the window's first frame** (MV-26). The
    // window's GPU device and its first pipelines stall every decoder
    // working while they come up (LX-15: ~90 ms, then ~37 ms — 2–3 frames
    // dropped per 4K tile, on every wall that opened with its tiles live).
    // So the window opens on an empty set, and the tiles are started the
    // ordinary way once it has drawn (`tiles::start_tiles`).
    let hold = !specs.is_empty();
    let opening: &[SourceSpec] = if hold { &[] } else { &specs };
    let sources = match cli.no_nmos {
        true => source::start_growable(opening, room, iface.as_deref())?,
        false => source::start_growable_without_sound(opening, room, iface.as_deref())?,
    };
    // One line per stream, and one for the tap: which device, and the
    // kernel buffer it was granted against what its flows wanted (R-44).
    // A held wall says them as its tiles start.
    if !hold {
        tiles::say_streams(&sources);
    }
    let composition = match hold {
        true => wall.compose(&vec![None; filled.len()])?.1,
        false => composition,
    };

    // The tiles go on the machine's node before the window opens, so a
    // controller can route to a wall that is still starting up rather than
    // finding nothing there for the first second of its life.
    let node_service_port = settings.config.bench_port(cli.node_service_port);
    let board: tiles::Board = Arc::default();
    let chrome = Arc::new(ChromeState::new(
        wall_settings.labels,
        wall_settings.stats,
        wall_settings.fullscreen,
    ));
    // MV-11: what is heard, as the wall was saved — decided by the control
    // thread from here on, and put into effect on the tiles' sounds by the
    // patch thread as they open.
    let ears: tiles::Ears = Arc::new(std::sync::Mutex::new(tiles::Listening {
        mix: wall_settings.mix.clone(),
        outlets: Vec::new(),
    }));
    let node = (!cli.no_nmos).then(|| {
        tiles::Node::attach(
            wall.clone(),
            node_service_port,
            filled.clone(),
            Arc::clone(&board),
            Arc::clone(&chrome),
            Arc::clone(&ears),
        )
    });

    let duration = cli
        .duration
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)));
    let warmup = cli
        .snapshot_after
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)))
        .unwrap_or(SNAPSHOT_WARMUP);

    // The outputs start before the window, so that a codec that is
    // missing or a socket that will not open is a sentence before anything
    // opens — fatal for a wall opened with `--resend` on the command line,
    // said on the page for a saved wall, which opens whatever happens.
    chrome.set_umd_lines(wall_settings.umd);
    chrome.set_half_rate(wall_settings.rate == Rate::Half);
    if let Some(gain) = cli.difference_gain.as_deref().and_then(|g| g.parse().ok()) {
        chrome.set_difference_gain(gain);
    }
    let fullscreen = wall_settings.fullscreen;
    // V-07: where the operator left the window, and how big. Not for a
    // headless wall, whose size is its snapshot's picture (MV-14).
    let place = wall_settings.window.filter(|_| !cli.headless);
    let page_port = wall_settings.page_port;
    let reopen = reopen_args(&cli, wall_settings.id.as_deref());
    let (control, walls) = control::Control::start(control::Setup {
        settings: std::mem::replace(&mut wall_settings, WallSettings::new(None)),
        saved,
        wall: wall.clone(),
        tiles: node.as_ref().map(tiles::Node::changer),
        board,
        chrome: Arc::clone(&chrome),
        ears,
        context: control::Context {
            node_service_port,
            codec_dir: cli.codec_dir.clone(),
            machine_interface: settings.config.interface(cli.iface.as_deref()),
            resend_key: cli.resend_key.clone(),
            resend20_key: cli.resend20_key.clone(),
            no_resend_nmos: cli.no_resend_nmos,
            no_resend20_nmos: cli.no_resend20_nmos,
            resend_idle: cli.resend_idle,
            resend20_idle: cli.resend20_idle,
            resend30_key: cli.resend30_key.clone(),
            no_resend30_nmos: cli.no_resend30_nmos,
            resend30_idle: cli.resend30_idle,
            config_path: settings.path.clone(),
            reopen,
            headless: cli.headless,
            watch_parent: cli.watch_parent,
            machine_prefix: format!("{} · ", settings.config.host_label()),
        },
        outputs_must_start: !as_saved,
    })?;
    // TERM, INT and HUP are a clean quit (MV-24), never the menu's Quit,
    // which is allowed to ask: closing the window is what the wall's own
    // restart already uses to end this process the ordinary way, with its
    // outputs and tiles taken off the node rather than left for their
    // leases.
    lunalux_view::termination::quit_on_termination("lunalux-multiview", QUIT_WITHIN, {
        let handle = control.handle();
        move || handle.quit()
    });
    write_sdps(&cli, &control.handle())?;

    let page = page::Page::serve(
        control.handle(),
        cli.page_port.unwrap_or(page_port),
        Duration::from_secs_f64(cli.claim_wait.unwrap_or(0.0).clamp(0.0, 60.0)),
    );
    match &page {
        Ok(page) => control.handle().page_opened(page.port()),
        // A wall with no page is still a wall: said, and it opens.
        Err(problem) => lunalux_log::say!("lunalux-multiview: no settings page — {problem}"),
    }
    if let Some(path) = &console {
        lunalux_log::say!(
            "lunalux-multiview: this wall's words go to {}",
            path.display()
        );
    }

    let menu = control.menu();
    let (opened_tx, opened_rx) = std::sync::mpsc::channel::<()>();
    // MV-14: the same wall either way; headless only has no window.
    let run = if cli.headless {
        lunalux_log::say!(
            "lunalux-multiview: headless — no window; the wall is its outputs, and its page \
             shows a snapshot"
        );
        app::run_headless
    } else {
        app::run
    };
    let report = run(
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
            app_id: Some(app::MULTIVIEW_APP_ID.to_string()),
            fullscreen,
            on_start: Some({
                let to_patch_thread = node.as_ref().map(tiles::Node::patcher_sender);
                let to_control = control.handle();
                // MV-26: with no node, a thread of its own opens the held
                // tiles; with one, its patch thread does (one patcher).
                let opener =
                    (hold && node.is_none()).then(|| (wall.clone(), filled.clone(), opened_rx));
                Box::new(move |patcher: app::Patcher| {
                    to_control.window_opened(patcher.window());
                    if let Some(to_patch_thread) = to_patch_thread {
                        let _ = to_patch_thread.send(patcher);
                    } else if let Some((wall, filled, opened)) = opener {
                        tiles::open_after_first_frame(wall, filled, room, patcher, opened);
                    }
                }) as Box<dyn FnOnce(app::Patcher) + Send>
            }),
            on_first_frame: hold.then(|| {
                let changer = node.as_ref().map(tiles::Node::changer);
                Box::new(move || match changer {
                    Some(changer) => {
                        let _ = changer.send(tiles::Change::Open { room });
                    }
                    None => {
                        let _ = opened_tx.send(());
                    }
                }) as Box<dyn FnOnce() + Send>
            }),
            walls,
            wall: Some(WallChrome {
                state: chrome,
                menu,
            }),
            position: place.and_then(|place| place.position),
            size: place.map(|place| place.size),
            ..Default::default()
        },
    );

    // The page goes first, so nothing can ask for a change while the wall
    // is coming down; then the outputs' numbers are said and they are
    // taken off the node; the tiles last, once the window has gone.
    drop(page);
    let control::Outputs {
        resend,
        resend20,
        resend30,
    } = control.stop();
    let report = report?;
    drop(node);
    report_run(&report);
    if let Some(resend) = &resend {
        report_resend(resend);
    }
    if let Some(resend20) = &resend20 {
        report_resend20(resend20);
    }
    if let Some(resend30) = &resend30 {
        report_resend30(resend30);
    }
    // Dropped after their numbers are printed, and before the process
    // ends, so the senders come off the node rather than waiting for their
    // leases.
    drop(resend);
    drop(resend20);
    drop(resend30);
    Ok(())
}

/// What the sound output did (MV-11): packets on the wire, and what its
/// mix filled with silence or dropped — the honest count of sounds
/// carried between clocks.
fn report_resend30(sound: &resend30::ReSend30) {
    let stats = sound.stats();
    let tap = sound.mix_stats();
    lunalux_log::say!(
        "lunalux-multiview: sound — {} packets to {} ({}), {} gaps ({} samples of silence), {} \
         samples dropped to keep up{}",
        stats.packets_queued,
        sound.destination(),
        sound.shape().as_str(),
        tap.gaps,
        tap.underrun_samples,
        tap.late_samples,
        tap.refused_rate
            .map(|rate| format!("; refused a {rate} Hz sound, since nothing is resampled"))
            .unwrap_or_default(),
    );
}

/// How many tiles' worth of receive room a wall opens with, whatever its
/// layout: enough for a 4x4, so a wall switched from a 2x2 to a 4x4 on its
/// page has room to be routed to on every tile. Room is a count of flows a
/// tap may carry, not memory held for them.
const ROOM_FOR_RELAYOUT: usize = 16;

/// Which saved wall to open, claimed for this process: the one `which`
/// names, or with none named the first that is not open anywhere, or a
/// new one. Returns whether it was created just now.
fn open_saved(
    store: &WallStore,
    which: Option<&str>,
    cli: &Cli,
) -> Result<(WallSettings, saved::WallLock, bool), String> {
    let wait = Duration::from_secs_f64(cli.claim_wait.unwrap_or(0.0).clamp(0.0, 60.0));
    let claim = |id: &str| -> Result<Option<saved::WallLock>, String> {
        let until = std::time::Instant::now() + wait;
        loop {
            if let Some(lock) = store.claim(id)? {
                return Ok(Some(lock));
            }
            if std::time::Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    if let Some(which) = which {
        let (wall, created) = match store.find(which)? {
            Some(wall) => (wall, false),
            None if which.trim().parse::<u16>().is_ok_and(|n| n > 0) => {
                (WallSettings::new(Some(which.trim())), true)
            }
            None => {
                let names: Vec<String> = store
                    .list()
                    .iter()
                    .map(|wall| {
                        format!("{} ({})", wall.name, wall.id.as_deref().unwrap_or_default())
                    })
                    .collect();
                return Err(format!(
                    "there is no saved wall called `{which}`. This machine has {}. A number \
                     opens (or makes) that wall.",
                    if names.is_empty() {
                        "none yet".to_string()
                    } else {
                        names.join(", ")
                    }
                ));
            }
        };
        let id = wall.id.clone().unwrap_or_default();
        return match claim(&id)? {
            Some(lock) => Ok((wall, lock, created)),
            None => Err(format!(
                "{} is already open — its settings are at http://127.0.0.1:{}/",
                wall.name, wall.page_port
            )),
        };
    }
    // The icon: the first saved wall nobody has open, as it was left.
    for wall in store.list() {
        let id = wall.id.clone().unwrap_or_default();
        if let Some(lock) = store.claim(&id)? {
            return Ok((wall, lock, false));
        }
    }
    // Every saved wall is open (or there are none): a new one, the way a
    // second click on Viewer's icon opens a second window (V-05).
    let id = store.next_id();
    let lock = store
        .claim(&id)?
        .ok_or_else(|| format!("wall {id} is being opened by another process"))?;
    Ok((WallSettings::new(Some(&id)), lock, true))
}

/// A new wall's three outputs each take a free group of the site's pool,
/// as the machine's engine offers them, keeping the wall's own ports
/// (ADR 0037, N-29). With no engine answering, the wall keeps the groups
/// [`WallSettings::new`] gave it and says the network was not checked.
fn offer_groups(wall: &mut WallSettings, engine: u16) {
    match lunalux_node_service::groups::suggest(engine, &wall.resend_label(), 3) {
        Ok(offered) => {
            let groups: Vec<std::net::Ipv4Addr> =
                offered.groups.iter().map(|group| *group.ip()).collect();
            if let [pgm, raw, sound] = groups[..] {
                wall.resend.group = pgm;
                wall.resend20.group = raw;
                wall.resend30.group = sound;
                lunalux_log::say!(
                    "lunalux-multiview: {} sends on {pgm}, {raw} and {sound}: free on this \
                     network.",
                    wall.name
                );
            }
        }
        Err(why) => lunalux_log::say!(
            "lunalux-multiview: {} keeps its own groups — {why}",
            wall.name
        ),
    }
}

/// The command line's say about the wall's settings, as a change to them.
///
/// `given` says which flags count: every one for a wall built from its
/// flags, only the typed ones for a saved wall — the flag wins for this
/// run, and a flag left at its default has said nothing.
fn overrides(cli: &Cli, given: &dyn Fn(&str) -> bool, saved: bool) -> Result<Value, String> {
    let mut patch = json!({});
    if given("name") {
        if let Some(name) = &cli.name {
            patch["name"] = json!(name);
        }
    }
    if given("layout") && saved {
        // A layout file named on the command line is the caller's path,
        // relative to where they are, not to the walls directory.
        let path = std::path::Path::new(&cli.layout);
        patch["layout"] = match Layout::preset(&cli.layout) {
            Some(_) => json!(cli.layout),
            None => json!(std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .display()
                .to_string()),
        };
    }
    if given("iface") {
        if let Some(iface) = &cli.iface {
            patch["interface"] = json!(iface);
        }
    }
    if given("fullscreen") && (cli.fullscreen || !saved) {
        patch["fullscreen"] = json!(cli.fullscreen);
    }
    for (id, value) in [("labels", cli.labels), ("stats", cli.stats)] {
        if given(id) {
            if let Some(on) = value {
                patch[id] = json!(on);
            }
        }
    }
    if given("rate") {
        if let Some(rate) = &cli.rate {
            patch["rate"] = json!(rate);
        }
    }
    if given("page_port") {
        if let Some(port) = cli.page_port {
            patch["page_port"] = json!(port);
        }
    }

    let mut resend = serde_json::Map::new();
    if given("resend") && (cli.resend || !saved) {
        resend.insert("enabled".into(), json!(cli.resend));
    }
    if given("resend_dest") {
        let (group, port) = destination(&cli.resend_dest, "239.20.2.1:20000")?;
        resend.insert("group".into(), json!(group));
        resend.insert("port".into(), json!(port));
    }
    if given("resend_size") {
        resend.insert("size".into(), json!(cli.resend_size));
    }
    if given("resend_fps") {
        if let Some(fps) = cli.resend_fps {
            resend.insert("fps".into(), json!(fps));
        }
    }
    if given("resend_bpp") {
        if cli.resend_bpp <= 0.0 {
            return Err(format!(
                "--resend-bpp {} is not a bit rate; C-01 measured generator content transparent \
                 at 0.4–1.1 and camera content usable at 4–6",
                cli.resend_bpp
            ));
        }
        resend.insert("bpp".into(), json!(cli.resend_bpp));
    }
    if given("codec") {
        resend.insert("codec".into(), json!(cli.codec));
    }
    if given("resend_iface") {
        if let Some(iface) = &cli.resend_iface {
            resend.insert("interface".into(), json!(iface));
        }
    }
    if given("resend_label") {
        resend.insert("label".into(), json!(cli.resend_label));
    }
    if given("resend_labels") {
        resend.insert("labels".into(), json!(cli.resend_labels));
    }
    if let Some(on) = cli.resend_large_packets {
        resend.insert("large_packets".into(), json!(on));
    }
    if !resend.is_empty() {
        patch["resend"] = Value::Object(resend);
    }

    let mut resend20 = serde_json::Map::new();
    if given("resend20") && (cli.resend20 || !saved) {
        resend20.insert("enabled".into(), json!(cli.resend20));
    }
    if given("resend20_dest") {
        let (group, port) = destination(&cli.resend20_dest, "239.20.2.2:20002")?;
        resend20.insert("group".into(), json!(group));
        resend20.insert("port".into(), json!(port));
    }
    if given("resend20_size") {
        resend20.insert("size".into(), json!(cli.resend20_size));
    }
    if given("resend20_fps") {
        if let Some(fps) = cli.resend20_fps {
            resend20.insert("fps".into(), json!(fps));
        }
    }
    if given("resend20_iface") {
        if let Some(iface) = &cli.resend20_iface {
            resend20.insert("interface".into(), json!(iface));
        }
    }
    if given("resend20_label") {
        resend20.insert("label".into(), json!(cli.resend20_label));
    }
    if given("resend20_labels") {
        resend20.insert("labels".into(), json!(cli.resend20_labels));
    }
    if let Some(on) = cli.resend20_large_packets {
        resend20.insert("large_packets".into(), json!(on));
    }
    if !resend20.is_empty() {
        patch["resend20"] = Value::Object(resend20);
    }

    // MV-11.
    if given("sound") {
        if let Some(key) = &cli.sound {
            patch["sound"] = json!(key);
        }
    }
    if given("pair") {
        if let Some(pair) = cli.pair {
            patch["pair"] = json!(pair);
        }
    }
    let mut resend30 = serde_json::Map::new();
    if given("resend30") && (cli.resend30 || !saved) {
        resend30.insert("enabled".into(), json!(cli.resend30));
    }
    if given("resend30_dest") {
        let (group, port) = destination(&cli.resend30_dest, "239.20.3.1:20004")?;
        resend30.insert("group".into(), json!(group));
        resend30.insert("port".into(), json!(port));
    }
    if given("resend30_shape") {
        if let Some(shape) = &cli.resend30_shape {
            resend30.insert("shape".into(), json!(shape));
        }
    }
    if given("resend30_iface") {
        if let Some(iface) = &cli.resend30_iface {
            resend30.insert("interface".into(), json!(iface));
        }
    }
    if given("resend30_label") {
        resend30.insert("label".into(), json!(cli.resend30_label));
    }
    if !resend30.is_empty() {
        patch["resend30"] = Value::Object(resend30);
    }
    Ok(patch)
}

/// `group:port`, said as the flag has always said a bad one.
fn destination(text: &str, example: &str) -> Result<(String, u16), String> {
    let address = text
        .parse::<std::net::SocketAddrV4>()
        .map_err(|_| format!("`{text}` should be a destination like {example}"))?;
    Ok((address.ip().to_string(), address.port()))
}

/// This executable, and the arguments that open this wall again — what a
/// login item runs and what "Restart the wall" runs.
fn reopen_args(cli: &Cli, id: Option<&str>) -> Vec<String> {
    let exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "lunalux-multiview".to_string());
    let mut args = vec![exe];
    if let Some(id) = id {
        args.push("--wall".to_string());
        args.push(id.to_string());
    }
    // The housekeeping this run was given goes along: a wall reopened
    // without its codec directory would reopen with its outputs failed.
    let absolute = |path: &PathBuf| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.clone())
            .display()
            .to_string()
    };
    if let Some(config) = &cli.config {
        args.extend(["--config".to_string(), absolute(config)]);
    }
    if let Some(dir) = &cli.codec_dir {
        args.extend(["--codec-dir".to_string(), absolute(dir)]);
    }
    if let Some(port) = cli.node_service_port {
        args.extend(["--node-service-port".to_string(), port.to_string()]);
    }
    // A headless wall restarts headless (MV-14): it has no display to come
    // back on.
    if cli.headless {
        args.push("--headless".to_string());
    }
    args
}

/// `--resend-sdp` and `--resend20-sdp`: each running output's SDP, where
/// the command line asked for it.
fn write_sdps(cli: &Cli, control: &control::Handle) -> Result<(), String> {
    for (asked, which) in [
        (&cli.resend_sdp, "resend"),
        (&cli.resend20_sdp, "resend20"),
        (&cli.resend30_sdp, "resend30"),
    ] {
        let (Some(path), Some(sdp)) = (asked, control.sdp(which)) else {
            continue;
        };
        if path.as_os_str() == "-" {
            println!("{sdp}");
        } else {
            std::fs::write(path, &sdp).map_err(|e| format!("writing {}: {e}", path.display()))?;
            lunalux_log::say!("lunalux-multiview: wrote {}", path.display());
        }
    }
    Ok(())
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
    lunalux_log::say!("lunalux-multiview: -20 re-send — {}", late_line(&stats.tx));
    let (pacer, handover) = resend20.timing();
    lunalux_log::say!("lunalux-multiview: -20 re-send — {}", handover.line());
    lunalux_log::say!(
        "lunalux-multiview: -20 re-send — {}",
        pacer_line(&pacer, &stats.tx)
    );
}

/// The pacer's own account (MV-22): whether it held its burst boundaries,
/// and what a send call cost.
fn pacer_line(pacer: &lunalux_net::TxPacerSnapshot, tx: &lunalux_net::TxStatsSnapshot) -> String {
    format!(
        "pacer: {} of {} boundaries missed, emit {:.3} ms mean / {:.3} worst a burst, {:.1} \
         packets a send call, {:.2} µs a packet in the send call",
        pacer.missed_boundaries,
        pacer.bursts + pacer.missed_boundaries,
        match pacer.bursts_with_packets {
            0 => 0.0,
            n => pacer.emit_ns_total as f64 / n as f64 / 1e6,
        },
        pacer.emit_ns_max as f64 / 1e6,
        match pacer.send_calls {
            0 => 0.0,
            n => tx.packets as f64 / n as f64,
        },
        match tx.packets {
            0 => 0.0,
            n => pacer.emit_ns_total as f64 / n as f64 / 1e3,
        },
    )
}

/// The pacer's word on the wire (LX-11): packets that left after their
/// scheduled time, and by how much at worst.
fn late_line(tx: &lunalux_net::TxStatsSnapshot) -> String {
    format!(
        "{} of {} packets late (worst {:.3} ms, mean {:.3} ms late)",
        tx.packets_late,
        tx.packets,
        tx.late_ns_max as f64 / 1e6,
        tx.mean_late_ns().unwrap_or(0.0) / 1e6,
    )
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
    lunalux_log::say!("lunalux-multiview: re-send — {}", late_line(&stats.tx));
    // MV-22 (was MV-21): a frame the sender gave up on part-way through
    // left without its tail and was never counted as sent. Said, so a run
    // whose frames-sent figure looks wrong says why.
    lunalux_log::say!(
        "lunalux-multiview: re-send — {} packets dropped for want of a buffer, {} for a full \
         queue, {} slots the producer missed, {} slots deferred (a frame with less lead than its \
         encode went out whole a slot later)",
        stats.packets_dropped_no_buffer,
        stats.packets_dropped_queue_full,
        stats.slots_skipped,
        stats.slots_deferred,
    );
    let (pacer, handover) = resend.timing();
    lunalux_log::say!("lunalux-multiview: re-send — {}", handover.line());
    lunalux_log::say!(
        "lunalux-multiview: re-send — {}",
        pacer_line(&pacer, &stats.tx)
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
fn initial_tiles(
    cli: &Cli,
    wall: &tiles::Wall,
    settings: &WallSettings,
) -> Result<Vec<Option<tiles::Tenant>>, String> {
    // One per place (MV-32): a tile each, then each difference tile's A
    // and B.
    let mut filled: Vec<Option<tiles::Tenant>> = vec![None; wall.layout().place_count()];

    for assignment in &cli.tile {
        let (key, path) = assignment.split_once('=').ok_or_else(|| {
            format!("--tile wants `key=path`, and `{assignment}` has no `=` in it")
        })?;
        let index = wall.place_named(key)?;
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
        // Tiles only: a difference tile's inputs are named, never filled
        // in order.
        .filter(|(index, spec)| {
            spec.is_none()
                && *index < wall.layout().len()
                && !wall.layout().tiles()[*index].is_difference()
        })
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
    if filled.iter().all(Option::is_none)
        && cli.no_nmos
        && !settings.resend.enabled
        && !settings.resend20.enabled
    {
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
        // LX-10: a compressed tile's decode, on its own thread — what it
        // cost, how long a frame waited for it, and the frames it was too
        // busy for (received whole, never decoded; not packet loss).
        if let Some(coded) = &stream.coded {
            lunalux_log::say!(
                "lunalux-multiview: [{}] decode {:.2} ms mean, {:.2} worst; waited {:.2} ms mean, \
                 {:.2} worst; {} frames dropped, decoder behind",
                stream.label,
                coded.decode.mean_ms(),
                coded.decode.worst_ms(),
                coded.decode_wait.mean_ms(),
                coded.decode_wait.worst_ms(),
                coded.frames_dropped_decoder_behind,
            );
        }
        // MV-20: what half rate passed over on purpose — not in "dropped",
        // because nothing went wrong with it.
        if stats.frames_skipped_rate > 0 {
            lunalux_log::say!(
                "lunalux-multiview: [{}] half rate: {} frames ({} packets) skipped, one in {}",
                stream.label,
                stats.frames_skipped_rate,
                stats.packets_skipped_rate,
                stats.frame_stride.max(1),
            );
        }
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
         \x20   diff <x> <y> <w> <h> <key> [label...]\n\
         \n\
         is a difference tile: two inputs of its own, A and B, and the tile\n\
         shows A minus B, mid-grey where they are the same. Each input is a\n\
         receiver a controller routes to; on the command line they are\n\
         --tile <key>/a=... and --tile <key>/b=...\n\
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

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(args: &[&str]) -> (Option<String>, Vec<String>) {
        let matches = Cli::command()
            .try_get_matches_from(std::iter::once("lunalux-multiview").chain(args.iter().copied()))
            .expect("the arguments parse");
        let cli = Cli::from_arg_matches(&matches).expect("into the struct");
        (cli.wall, typed_arguments(&matches))
    }

    fn saved(args: &[&str]) -> bool {
        let (wall, typed) = launch(args);
        opens_saved(wall.as_deref(), &typed)
    }

    /// MV-32: a difference tile takes its two streams by `--tile
    /// <key>/a` and `<key>/b`, never in order and never in the tile itself.
    #[test]
    fn a_difference_tiles_inputs_are_named_on_the_command_line() {
        let wall = tiles::Wall::new(
            Layout::parse("tile 0 0 0.5 1 pgm\ndiff 0.5 0 0.5 1 diff\n").expect("a layout"),
            None,
            None,
        );
        let settings = WallSettings::new(None);
        let refused = |tile: &str| {
            let cli = Cli::try_parse_from(["lunalux-multiview", "--tile", tile]).expect("parses");
            match initial_tiles(&cli, &wall, &settings) {
                Err(error) => error,
                Ok(_) => panic!("{tile} should be refused"),
            }
        };
        let error = refused("diff=/nonexistent.sdp");
        assert!(error.contains("`diff/a` and `diff/b`"), "{error}");
        let error = refused("pgm/a=/nonexistent.sdp");
        assert!(error.contains("not a difference tile"), "{error}");
        let error = refused("diff/a=/nonexistent.sdp");
        assert!(
            error.contains("nonexistent"),
            "it got as far as the file: {error}"
        );
        assert_eq!(wall.place_named("diff/a"), Ok(2));
        assert_eq!(wall.place_named("diff/B"), Ok(3));

        // Streams given in order fill picture tiles only: a second has
        // nowhere to go.
        let cli = Cli::try_parse_from(["lunalux-multiview", "--synthetic", "1"]).expect("parses");
        let filled = initial_tiles(&cli, &wall, &settings).expect("one stream, one tile");
        assert_eq!(
            filled.iter().map(Option::is_some).collect::<Vec<_>>(),
            vec![true, false, false, false]
        );
        let cli = Cli::try_parse_from(["lunalux-multiview", "--synthetic", "2"]).expect("parses");
        assert!(initial_tiles(&cli, &wall, &settings).is_err());
    }

    /// The icon, a login item, and a test pointed at a machine of its own
    /// all open a saved wall. MV-10's first run on a real Mac opened a
    /// command-line wall here instead, because clap counts the `Cli` group
    /// as typed.
    #[test]
    fn a_bare_launch_opens_a_saved_wall() {
        assert!(saved(&[]));
        assert!(saved(&["--config", "/tmp/x.toml", "--codec-dir", "/tmp"]));
        assert!(saved(&["--wall", "2"]));
        assert!(saved(&["--wall", "Studio A", "--resend-size", "1280x720"]));
    }

    #[test]
    fn the_flags_this_tool_always_took_still_mean_a_wall_built_from_them() {
        assert!(!saved(&["--synthetic", "3"]));
        assert!(!saved(&["--layout", "3x3"]));
        assert!(!saved(&["--no-nmos"]));
        assert!(!saved(&["--resend", "--resend-dest", "239.1.1.1:5000"]));
        assert!(!saved(&["--config", "/tmp/x.toml", "--layout", "2x2"]));
    }

    /// A default is not a choice: only what was typed overrides a saved
    /// wall.
    #[test]
    fn only_typed_flags_count() {
        let (_, typed) = launch(&["--wall", "1", "--resend-size", "1280x720"]);
        assert!(typed.contains(&"resend_size".to_string()));
        assert!(!typed.contains(&"resend_dest".to_string()), "{typed:?}");
        assert!(!typed.contains(&"layout".to_string()), "{typed:?}");
        let (_, typed) = launch(&["--wall", "1"]);
        let given = |id: &str| typed.iter().any(|t| t == id);
        let cli = Cli::try_parse_from(["lunalux-multiview", "--wall", "1"]).expect("parses");
        assert_eq!(overrides(&cli, &given, true).expect("fine"), json!({}));
    }

    /// What a login item and "Restart the wall" run: this wall, and the
    /// housekeeping it was opened with — never this run's overrides.
    #[test]
    fn a_wall_reopens_as_itself_with_its_housekeeping() {
        let cli = Cli::try_parse_from([
            "lunalux-multiview",
            "--codec-dir",
            "/tmp",
            "--node-service-port",
            "7890",
            "--resend-size",
            "1280x720",
        ])
        .expect("parses");
        let args = reopen_args(&cli, Some("2"));
        let tmp = std::fs::canonicalize("/tmp")
            .expect("/tmp is there")
            .display()
            .to_string();
        let expected = [
            "--wall",
            "2",
            "--codec-dir",
            &tmp,
            "--node-service-port",
            "7890",
        ];
        assert_eq!(args[1..], expected.map(String::from));
    }

    #[test]
    fn a_flag_with_wall_is_an_override_for_this_run() {
        let args = [
            "lunalux-multiview",
            "--wall",
            "1",
            "--resend-size",
            "1280x720",
            "--labels",
            "off",
        ];
        let cli = Cli::try_parse_from(args).expect("parses");
        let (_, typed) = launch(&args[1..]);
        let given = |id: &str| typed.iter().any(|t| t == id);
        let patch = overrides(&cli, &given, true).expect("fine");
        assert_eq!(
            patch,
            json!({ "labels": false, "resend": { "size": "1280x720" } })
        );
    }
}
