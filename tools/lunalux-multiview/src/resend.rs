//! The wall, leaving this machine as its own ST 2110-22 stream.
//!
//! This is the tool's half of MV-02: the codec, the destination, the SDP
//! and the NMOS registration. `lunalux_view::resend` is the render
//! thread's half, and the join between them is [`WallSink`] — a raster,
//! some frames, and whether the sender wants one right now.
//!
//! # The path, and what it costs
//!
//! ```text
//!   tiles' wire bytes (already on the GPU for the window)
//!        └─▶ compose ─▶ three IOSurfaces, 4:4:4 10-bit planar
//!                            └─▶ encode_begin ─▶ packets ─▶ pacer ─▶ wire
//! ```
//!
//! **No conversion, no readback, no staging, and no pgroups anywhere.**
//! Three ADRs converge on that sentence: ADR 0025's addendum allocates
//! per-plane surfaces, `codec-plugin.md` ruling 8 makes a frame at the
//! codec boundary planar samples, and the surface rule from C-05's review
//! engages surfaces exactly when the frame's chroma equals the codec's.
//! ADR 0026 decision 4 configures the codec 4:4:4, so the compositor is
//! asked for 4:4:4 and the rule is satisfied — which is what the architect
//! ruled MV-02 would make true, and this is the caller that does.
//!
//! **It is asserted, not assumed.** [`Resend::start`] refuses to start a
//! re-send whose frames came back as host buffers, by name and with the
//! reason, rather than quietly staging 12.4 MB a frame through host memory
//! and reporting a working stream. A run that staged is a failed run.
//!
//! # An NMOS citizen like every other sender
//!
//! Registered on the machine's node through the loopback registration
//! service (ADR 0022), the same door the tiles go through as receivers and
//! the OBS output goes through as a sender (O-03). A controller enabling
//! it starts the transmission and disabling it stops it; the lease is
//! renewed while the process lives, so `kill -9` clears the sender within
//! the lease window (R-35) instead of leaving a ghost advertising a stream
//! nobody is sending. With no node service running there is no NMOS
//! presence and the wall is still sent where `--resend-dest` says, which
//! is ADR 0022's honest-degradation rule and the manual path staying
//! first-class.

use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_codec_host::{Chroma, CodecPlugin, CodecRegistry};
use lunalux_node_service::Client;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedSender, CodedSenderConfig, CodedSenderStatsSnapshot, Engine, PlanarFrame, ProducerFrames,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_view::resend::{ComposeStats, WallSink};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::planar::PlanarChroma;

/// How often the sender's thread asks the node service what a controller
/// has decided. The tiles' patch loop uses the same cadence for the same
/// reason: it is a lock and a map lookup, far below what an operator
/// notices.
const POLL: Duration = Duration::from_millis(250);

/// The app name the re-send registers under.
///
/// The same as the tiles', deliberately: one app on this machine owns both
/// the wall's inputs and its output, and the service derives a resource's
/// namespace from it — so a wall's sender and its tiles live together in a
/// controller's list rather than looking like two programs.
const APP: &str = "lunalux-multiview";

/// What a re-send needs to know, from the command line.
pub struct ReSendOptions {
    pub destination: SocketAddrV4,
    pub interface: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target bits per pixel x 1000. C-01's figures: 400 is where a luma
    /// ramp went transparent, 4000 is camera content's working number.
    pub bpp_x1000: u32,
    /// Where to look for codec plugins, if not the user's own directory.
    pub codec_dir: Option<std::path::PathBuf>,
    /// Which codec, by id or by media subtype.
    pub codec: String,
    /// The key the node remembers this sender by — the stable id, never
    /// shown to anyone (ADR 0022).
    pub key: String,
    /// What a controller sees. `multiview.PGM` by default, carrying
    /// M6-08's literal-middle-word convention.
    pub label: String,
    /// Skip the node entirely; the wall still goes where it was told.
    pub no_nmos: bool,
    pub node_service_port: u16,
    /// Whether the transmission starts on, for a run with no controller
    /// in it. A controller's activation still wins afterwards.
    pub start_enabled: bool,
    /// Whether the wall carries its tiles' names and no-signal lines
    /// (MV-04's `--resend-labels`). On unless an operator said otherwise.
    pub labels: bool,
}

/// The running re-send: an engine, a compressed sender, and its NMOS
/// presence.
pub struct Resend {
    /// Held because it owns the session; never used after construction.
    _engine: Engine,
    sender: Arc<CodedSender>,
    enabled: Arc<AtomicBool>,
    /// Frames the render thread handed over, so a run can report what the
    /// producer did as well as what the sender did.
    submitted: Arc<AtomicU64>,
    /// What composing the wall cost, pushed here by the render thread each
    /// pass so the end-of-run panel has it without reaching across a
    /// thread boundary.
    compose: Arc<Mutex<ComposeStats>>,
    node: Option<NodePresence>,
    raster: (u32, u32),
    labels: bool,
    /// Kept alive for the plugin's sake: a `CodecPlugin` borrows its
    /// dylib's lifetime from the registry that loaded it.
    _registry: CodecRegistry,
}

impl Resend {
    /// Configure a compressed sender for the wall and start it.
    ///
    /// Everything a person can fix comes back here, before a window is
    /// opened: no such codec, a codec that refuses this geometry, a socket
    /// that will not open — and the one this brief adds, a frame pool that
    /// came back as host buffers.
    pub fn start(options: &ReSendOptions) -> Result<Self, String> {
        let (registry, plugin) = load_codec(options)?;

        let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
        let mut engine = Engine::new(timebase);
        let sender = engine
            .add_coded_sender(sender_config(options, &plugin)?, &plugin)
            .map_err(|e| format!("the wall's sender would not start: {e}"))?;

        // **The assertion the acceptance turns on.** `surface_path` is the
        // session's own answer, recorded when it allocated rather than
        // inferred here — and a `false` means every frame would be staged
        // through host memory, which is the one thing this path exists not
        // to do. Refused by name, with what to do about it, rather than
        // run as a stream that looks fine and is secretly paying 12.4 MB a
        // frame.
        if !sender.surface_path() {
            return Err(format!(
                "the wall's frames came back as host buffers rather than IOSurfaces, so every \
                 frame would be staged through host memory — which is exactly what this path \
                 exists to avoid. The codec `{}` must accept 4:4:4 frames (ADR 0026 decision 4) \
                 and this machine must be able to allocate three {}x{} surfaces.",
                options.codec, options.width, options.height
            ));
        }

        let sender = Arc::new(sender);
        let enabled = Arc::new(AtomicBool::new(options.start_enabled));
        let node = (!options.no_nmos).then(|| {
            NodePresence::attach(
                options,
                &sender.sdp(),
                Arc::clone(&enabled),
                Arc::clone(&sender),
            )
        });

        lunalux_log::say!(
            "lunalux-multiview: re-sending the wall as {} to {} ({}x{} {} fps, {} bpp, 4:4:4 \
             10-bit, surface path)",
            plugin.info().media_subtype,
            options.destination,
            options.width,
            options.height,
            options.fps,
            options.bpp_x1000 as f64 / 1000.0,
        );

        Ok(Self {
            _engine: engine,
            sender,
            enabled,
            submitted: Arc::new(AtomicU64::new(0)),
            compose: Arc::new(Mutex::new(ComposeStats::default())),
            node,
            raster: (options.width, options.height),
            labels: options.labels,
            _registry: registry,
        })
    }

    /// The SDP a receiver is handed — ADR 0026 decision 3's private
    /// mapping, said plainly.
    pub fn sdp(&self) -> String {
        self.sender.sdp()
    }

    /// The sink the window composes into.
    pub fn sink(&self) -> Box<dyn WallSink> {
        Box::new(Sink {
            sender: Arc::clone(&self.sender),
            enabled: Arc::clone(&self.enabled),
            submitted: Arc::clone(&self.submitted),
            compose: Arc::clone(&self.compose),
            raster: self.raster,
            labels: self.labels,
        })
    }

    /// Counters as of now — the C-01 panel's numbers for this sender.
    pub fn stats(&self) -> CodedSenderStatsSnapshot {
        self.sender.stats()
    }

    /// Frames the window handed over.
    pub fn submitted(&self) -> u64 {
        self.submitted.load(Ordering::Relaxed)
    }

    /// What composing the wall cost — the other half of the per-frame
    /// bill, beside the codec's encode time.
    pub fn compose(&self) -> ComposeStats {
        *self
            .compose
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the transmission is on right now.
    ///
    /// Read by the acceptance harness, which drives an IS-05 enable and
    /// disable and has to be able to see the sender agree.
    #[allow(dead_code)]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// The line the no-signal card and the log show about this sender's
    /// NMOS presence.
    pub fn identity(&self) -> Option<String> {
        self.node.as_ref().and_then(NodePresence::identity)
    }
}

/// The `WallSink` the render thread sees: four questions and two verbs,
/// and nothing about codecs in any of them.
struct Sink {
    sender: Arc<CodedSender>,
    enabled: Arc<AtomicBool>,
    submitted: Arc<AtomicU64>,
    compose: Arc<Mutex<ComposeStats>>,
    raster: (u32, u32),
    /// Fixed for the sink's life, like the raster: a flow whose burnt-in
    /// text came and went mid-stream is not something a downstream
    /// recorder should have to cope with. `--resend-labels` is a start-up
    /// choice, not a control-plane one.
    labels: bool,
}

impl WallSink for Sink {
    fn raster(&self) -> (u32, u32) {
        self.raster
    }

    fn labels(&self) -> bool {
        self.labels
    }

    fn slots(&self) -> usize {
        self.sender
            .planar_pool()
            .map(lunalux_stream::PlanarFramePool::frames)
            .unwrap_or(0)
    }

    fn plane_geometry(&self) -> ([usize; 3], [u32; 3]) {
        match self.sender.planar_pool() {
            Some(pool) => {
                let geometry = pool.geometry();
                (geometry.plane_samples(), geometry.plane_rows())
            }
            // Unreachable through `Resend::start`, which refuses a sender
            // with no planar pool; answered rather than panicked because a
            // window is not the place to discover a configuration fault.
            None => ([0; 3], [0; 3]),
        }
    }

    fn acquire(&self) -> Option<PlanarFrame> {
        self.sender.acquire_planar()
    }

    fn submit(&self, frame: PlanarFrame) {
        self.submitted.fetch_add(1, Ordering::Relaxed);
        self.sender.submit_planar(frame);
    }

    fn report_compose(&self, stats: ComposeStats) {
        *self
            .compose
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = stats;
    }

    fn wants_frames(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

/// This sender, advertised on the machine's node and obeying IS-05.
struct NodePresence {
    /// Held, not read: this is the registration's lifetime. Dropping it
    /// gives the lease back and takes the sender off the machine's node,
    /// which is the whole of what this field does.
    _client: Arc<Client>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// What the last `presence()` said, so `identity` can answer without
    /// taking the client's lock on the window thread.
    note: Arc<Mutex<Option<String>>>,
}

impl NodePresence {
    fn attach(
        options: &ReSendOptions,
        sdp: &str,
        enabled: Arc<AtomicBool>,
        sender: Arc<CodedSender>,
    ) -> Self {
        let client = Arc::new(Client::attach(
            APP,
            &std::process::id().to_string(),
            options.node_service_port,
        ));
        client.register_sender(
            &options.key,
            &options.label,
            "The composed wall of the LunaLux multiviewer on this machine, as a compressed \
             ST 2110-22 flow",
            sdp,
            options.interface.as_deref(),
            // Controllable: the whole point is that a controller starts
            // and stops the transmission without anything being typed.
            true,
        );
        // Say what we are already doing, so a controller that connects
        // later sees the truth rather than a default.
        client.sender_transmitting(&options.key, enabled.load(Ordering::Relaxed));

        let stop = Arc::new(AtomicBool::new(false));
        let note = Arc::new(Mutex::new(None));
        let thread = {
            let (client, stop, note) = (Arc::clone(&client), Arc::clone(&stop), Arc::clone(&note));
            let key = options.key.clone();
            let label = options.label.clone();
            std::thread::Builder::new()
                .name("lunalux-multiview-resend".into())
                .spawn(move || {
                    obey(&client, &stop, &note, &key, &label, &enabled, &sender);
                })
                .ok()
        };
        Self {
            _client: client,
            stop,
            thread,
            note,
        }
    }

    fn identity(&self) -> Option<String> {
        self.note
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for NodePresence {
    /// Ends the thread and gives the lease back, so a wall that was quit
    /// leaves no sender advertising a stream nobody is sending. A wall
    /// that was killed leaves it until the lease expires, which is the
    /// promise every client of this service makes (R-35).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // The client's own `Drop` gives the lease back, and it runs when
        // this struct's last field does — there is nothing to do by hand.
    }
}

/// Carry out what a controller has decided, until the run ends.
///
/// A *desired state* to reconcile, never an edge to catch — the same
/// contract the tiles' patch loop keeps: a message lost to a dropped
/// connection costs a resync, not a sender stuck on when a controller
/// thinks it is off.
fn obey(
    client: &Client,
    stop: &AtomicBool,
    note: &Mutex<Option<String>>,
    key: &str,
    label: &str,
    enabled: &AtomicBool,
    sender: &CodedSender,
) {
    let mut said_presence = false;
    let said_by = std::time::Instant::now() + Duration::from_secs(3);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);

        if !said_presence {
            let presence = client.presence();
            if presence.attached || std::time::Instant::now() >= said_by {
                // Said whether or not it worked. "This machine has no node
                // service running, so nothing can start or stop this
                // sender" matters to an operator exactly as much as the
                // good news — ADR 0022's honest-degradation rule, which
                // MV-01 found the hard way when a wrong port produced
                // silence.
                lunalux_log::say!(
                    "lunalux-multiview: re-send — {}",
                    presence.note.replace('\n', " · ")
                );
                *note.lock().unwrap_or_else(|p| p.into_inner()) = Some(match presence.node_label {
                    Some(node) => format!("{node} · the wall is routable over NMOS as {label}"),
                    None => presence.note.lines().next().unwrap_or_default().to_string(),
                });
                said_presence = true;
            }
        }

        let Some(change) = client.take_sender_change(key) else {
            continue;
        };
        let was = enabled.swap(change.transmitting, Ordering::Relaxed);
        if was == change.transmitting {
            continue;
        }
        client.sender_transmitting(key, change.transmitting);
        let stats = sender.stats();
        lunalux_log::say!(
            "lunalux-multiview: re-send {} over NMOS ({} frames, {} packets so far)",
            if change.transmitting {
                "started"
            } else {
                "stopped"
            },
            stats.frames_sent,
            stats.packets_queued,
        );
    }
}

/// Find the codec a re-send was asked for, in the directory it was pointed
/// at or the operator's own.
fn load_codec(options: &ReSendOptions) -> Result<(CodecRegistry, CodecPlugin), String> {
    let registry = CodecRegistry::load(options.codec_dir.as_deref())
        .map_err(|e| format!("looking for codec plugins: {e}"))?;
    for note in registry.notes() {
        lunalux_log::say!("lunalux-multiview: {note}");
    }
    let plugin = registry
        .find_by_id(&options.codec)
        .or_else(|| registry.find_by_subtype(&options.codec))
        .ok_or_else(|| {
            format!(
                "no codec `{}` was found. Loaded: {}. A plugin is a dylib in the codec \
                 directory; --codec-dir points at another one.",
                options.codec,
                match registry.plugins().len() {
                    0 => "nothing".to_string(),
                    _ => registry
                        .plugins()
                        .iter()
                        .map(|p| p.info().codec_id.clone())
                        .collect::<Vec<_>>()
                        .join(", "),
                }
            )
        })?
        .clone();
    Ok((registry, plugin))
}

/// What the wall's sender is.
fn sender_config(
    options: &ReSendOptions,
    plugin: &CodecPlugin,
) -> Result<CodedSenderConfig, String> {
    let mut config = CodedSenderConfig::new(
        options.destination,
        plugin.info().media_subtype.clone(),
        // The raster underneath the compression. `format` describes what a
        // *decoder* produces at the far end and what the flow's SDP says
        // the picture is; it is not what this sender's producer hands over
        // — `producer` below is, and ruling 1 keeps those two questions
        // apart.
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        options.width,
        options.height,
        Rational::new(options.fps, 1),
    )
    .map_err(|e| format!("the wall's sender configuration: {e}"))?;

    config.name = format!("lunalux multiview — {}", options.label);
    config.interface = match &options.interface {
        Some(name) => lunalux_net::InterfaceSelector::Name(name.clone()),
        None => lunalux_net::InterfaceSelector::Default,
    };
    config.multicast_loop = options.destination.ip().is_multicast();
    config.bpp_x1000 = options.bpp_x1000;

    // **The two lines this whole brief is about.** The producer hands over
    // planar 4:4:4 samples it wrote itself, and the codec is configured
    // 4:4:4 (ADR 0026 decision 4). They are equal, so the surface rule
    // engages and nothing converts or stages anywhere on this path.
    config.producer = ProducerFrames::Planar {
        chroma: Chroma::Yuv444,
    };
    config.chroma = Chroma::Yuv444;
    debug_assert_eq!(
        config.frame_planar_chroma(),
        Some(PlanarChroma::Yuv444),
        "the wall composes 4:4:4"
    );

    Ok(config)
}
