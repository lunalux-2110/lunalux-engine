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
//!        └─▶ compose ─▶ three IOSurfaces (dma-bufs on Linux), 4:4:4 10-bit planar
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
use std::time::{Duration, Instant};

use lunalux_codec_host::{Chroma, CodecPlugin, CodecRegistry};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedSender, CodedSenderConfig, CodedSenderInterval, CodedSenderStatsSnapshot, Engine,
    PlanarFrame, ProducerFrames,
};
use lunalux_view::resend::{ComposeStats, WallSink};

use crate::nmos_sender::{Advert, SenderPresence};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::planar::PlanarChroma;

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
    /// Large packets (ADR 0035, TR-10): the one 8000-byte payload budget,
    /// with the packet pool scaled to hold about the same bytes and the
    /// file declaring `MAXUDP`.
    pub large_packets: bool,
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
    /// The sender's NMOS presence, which lives as long as it.
    node: Option<SenderPresence>,
    raster: (u32, u32),
    /// Whether the wall's words are burnt in. Shared with every sink this
    /// re-send hands out, so switching labels off on the wall's page takes
    /// them off the wire at the next frame rather than at the next start
    /// (MV-10).
    labels: Arc<AtomicBool>,
    /// Held by every sink this re-send hands out. When this is the only
    /// holder left, the render thread has let go of the sinks and the
    /// sender can be torn down without a frame in flight into it (MV-10).
    lease: Arc<()>,
    /// Where it goes, at what rate, and on which clock — for the wall's
    /// page.
    destination: SocketAddrV4,
    fps: u32,
    clock: String,
    /// What the flow calls itself (`pyrowave`), carried so every sink
    /// this re-send hands out can name it in its tick.
    media_subtype: String,
    /// The run-log tick's cadence state, shared by every sink so a wall
    /// writes one line per interval rather than one per sink (C-08).
    tick: Arc<Mutex<TickClock>>,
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

        // This machine's PTP clock when it has one (MV-10): the SDP names
        // whichever clock this is, because the engine reads it off here.
        let (timebase, clock) = crate::clock::timebase();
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
                "the wall's frames came back as host buffers rather than GPU surfaces \
                 (IOSurfaces on a Mac, dma-bufs on Linux), so every frame would be staged \
                 through host memory — which is exactly what this path exists to avoid. The \
                 codec `{}` must accept 4:4:4 frames (ADR 0026 decision 4) and GPU frames, and \
                 this machine must be able to allocate three {}x{} surfaces.",
                options.codec, options.width, options.height
            ));
        }

        let sender = Arc::new(sender);
        let enabled = Arc::new(AtomicBool::new(options.start_enabled));
        let node = (!options.no_nmos).then(|| {
            let counting = Arc::clone(&sender);
            SenderPresence::attach(
                Advert {
                    key: &options.key,
                    label: &options.label,
                    description: "The composed wall of the LunaLux multiviewer on this machine, \
                                  as a compressed ST 2110-22 flow",
                    sdp: &sender.sdp(),
                    interface: options.interface.as_deref(),
                    node_service_port: options.node_service_port,
                    what: "re-send",
                },
                Arc::clone(&enabled),
                Box::new(move || {
                    let stats = counting.stats();
                    format!(
                        "{} frames, {} packets so far",
                        stats.frames_sent, stats.packets_queued
                    )
                }),
            )
        });

        lunalux_log::say!(
            "lunalux-multiview: re-sending the wall as {} to {} ({}x{} {} fps, {} bpp, 4:4:4 \
             10-bit, surface path), {clock}",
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
            labels: Arc::new(AtomicBool::new(options.labels)),
            lease: Arc::new(()),
            destination: options.destination,
            fps: options.fps,
            clock,
            media_subtype: plugin.info().media_subtype.clone(),
            tick: Arc::new(Mutex::new(TickClock {
                started: Instant::now(),
                last: None,
            })),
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
            fps: self.fps,
            sender: Arc::clone(&self.sender),
            enabled: Arc::clone(&self.enabled),
            submitted: Arc::clone(&self.submitted),
            compose: Arc::clone(&self.compose),
            raster: self.raster,
            labels: Arc::clone(&self.labels),
            media_subtype: self.media_subtype.clone(),
            tick: Arc::clone(&self.tick),
            _lease: Arc::clone(&self.lease),
        })
    }

    /// Burn the wall's words in, or stop (MV-10). Takes effect at the next
    /// composed frame.
    pub fn set_labels(&self, on: bool) {
        self.labels.store(on, Ordering::Relaxed);
    }

    /// Stop composing into this sender, ahead of taking it down: the
    /// render thread stops asking it for frames at its next pass.
    pub fn stop_frames(&self) {
        self.enabled.store(false, Ordering::Relaxed);
    }

    /// Whether every sink this re-send handed out has been let go of — the
    /// render thread's cue, read from here, that tearing it down now cannot
    /// catch a frame on its way in.
    pub fn released(&self) -> bool {
        Arc::strong_count(&self.lease) == 1
    }

    /// Where the wall is going.
    pub fn destination(&self) -> SocketAddrV4 {
        self.destination
    }

    /// The raster and rate it is going at.
    pub fn format(&self) -> (u32, u32, u32) {
        (self.raster.0, self.raster.1, self.fps)
    }

    /// Which clock it runs on, in a sentence.
    pub fn clock(&self) -> &str {
        &self.clock
    }

    /// What the machine's node says about this sender — how a controller
    /// finds it, or why nothing can — for the wall's page.
    pub fn nmos(&self) -> Option<String> {
        self.node.as_ref().and_then(SenderPresence::identity)
    }

    /// What a controller calls it from now on (N-28) — the stream itself
    /// goes on as it was.
    pub fn relabel(&self, label: &str) {
        if let Some(node) = &self.node {
            node.relabel(label);
        }
    }

    /// What the flow calls itself (`pyrowave`).
    pub fn media_subtype(&self) -> &str {
        &self.media_subtype
    }

    /// Counters as of now — the C-01 panel's numbers for this sender.
    pub fn stats(&self) -> CodedSenderStatsSnapshot {
        self.sender.stats()
    }

    /// The pacer's figures and when the window's frames reached the sender
    /// against their slots (MV-22): together, whether a late packet was
    /// handed over late or left late.
    pub fn timing(
        &self,
    ) -> (
        lunalux_stream::TxPacerSnapshot,
        lunalux_stream::HandOverSnapshot,
    ) {
        (self.sender.pacer(), self.sender.handover())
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

    /// Whether the transmission is on right now — off when a controller
    /// stopped it over IS-05.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

/// The `WallSink` the render thread sees: four questions and two verbs,
/// and nothing about codecs in any of them.
struct Sink {
    /// The output's rate, so the window composes only the frames it will
    /// send (MV-19).
    fps: u32,
    sender: Arc<CodedSender>,
    enabled: Arc<AtomicBool>,
    submitted: Arc<AtomicU64>,
    compose: Arc<Mutex<ComposeStats>>,
    raster: (u32, u32),
    /// Whether the wall's words are burnt in. Read every frame since
    /// MV-10: the operator switching labels off on the wall's page is a
    /// deliberate act, and the stream should do it then — not a start-up
    /// choice that needs the output restarted to take effect.
    labels: Arc<AtomicBool>,
    /// What the flow calls itself, for the tick's message line.
    media_subtype: String,
    /// When this sender last wrote a periodic tick to the run log, and
    /// when the run began (C-08).
    ///
    /// Shared with every clone of the sink so a wall with more than one
    /// of them still writes one tick per interval rather than one each.
    tick: Arc<Mutex<TickClock>>,
    /// The re-send's lease: see [`Resend::released`].
    _lease: Arc<()>,
}

/// The cadence state behind [`Sink`]'s periodic tick.
struct TickClock {
    started: Instant,
    last: Option<Instant>,
}

impl TickClock {
    /// How long the run has been going, if a tick is due now — and
    /// claiming the interval if so.
    ///
    /// Separated from the emitting so the cadence can be tested without
    /// a GPU, a codec or a window between the test and the question.
    fn due(&mut self, now: Instant) -> Option<Duration> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < TICK)
        {
            return None;
        }
        self.last = Some(now);
        Some(now.duration_since(self.started))
    }
}

/// How often the re-send writes a tick.
///
/// One second, which is `lunalux-view`'s run-log cadence and the raw
/// sender's: a trend is read across minutes, and a file with a line a
/// second per stream is already what every other tool in this project
/// produces.
const TICK: Duration = Duration::from_secs(1);

impl Sink {
    /// Write this sender's periodic tick, if a tick is due (C-08).
    ///
    /// **Why here.** The 45-minute GPU-encode soak of 2026-09-16 could
    /// report only a teardown mean, so a thermal knee at minute 20 would
    /// have been invisible — a handful of slow frames averaged against
    /// 160,000 fast ones. The raw sender has written a periodic tick
    /// since L-01; this one had none, and the frame-submit path is where
    /// it belongs, because it is the one place that runs once per
    /// composed frame and holds the sender.
    ///
    /// **What it costs a run that did not ask for it**: one relaxed
    /// atomic load. The gate is checked before the clock is, so with
    /// `--log` off nothing here locks, reads a counter or builds a
    /// string.
    fn maybe_tick(&self) {
        if !lunalux_log::is_on() {
            return;
        }
        let Some(elapsed) = self
            .tick
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .due(Instant::now())
        else {
            return;
        };

        // Taken inside the tick and nowhere else, so the window it covers
        // is exactly the gap between this line and the previous one.
        emit_tick(
            &self.media_subtype,
            elapsed,
            &self.sender.stats(),
            &self.sender.take_interval(),
        );
    }
}

/// Write one compressed-sender tick to the run log.
///
/// Takes the numbers rather than the sender, so the record's shape — the
/// thing a soak analysis reads months later — can be tested without a
/// GPU, a codec and a window standing between the test and the question.
fn emit_tick(
    media_subtype: &str,
    elapsed: Duration,
    stats: &CodedSenderStatsSnapshot,
    interval: &CodedSenderInterval,
) {
    lunalux_log::event("coded_sender_tick")
        .about("re-send")
        .message(format!("video/{media_subtype}"))
        .field("elapsed_ms", elapsed.as_millis() as u64)
        .field("frames_sent", stats.frames_sent)
        .field("packets_queued", stats.packets_queued)
        .field("coded_bytes", stats.coded_bytes)
        .field("bits_per_frame", stats.bits_per_frame())
        .field("packets_per_frame", stats.packets_per_frame())
        .field("frames_dropped_encode", stats.frames_dropped_encode)
        .field("frames_dropped_queue_full", stats.frames_dropped_queue_full)
        .field("slots_skipped", stats.slots_skipped)
        .field("slots_deferred", stats.slots_deferred)
        // **The interval figures, which are the point.** Everything above
        // is cumulative and readable from the teardown panel too; these
        // three are the only numbers in the file that can show a trend,
        // and they are zeroed by the read that produced them.
        .field("encode_interval_frames", interval.encode.count)
        .field("encode_interval_mean_ns", interval.encode.mean_ns)
        .field("encode_interval_worst_ns", interval.encode.worst_ns)
        .emit();
}

impl WallSink for Sink {
    fn raster(&self) -> (u32, u32) {
        self.raster
    }

    fn frame_period(&self) -> Option<std::time::Duration> {
        (self.fps > 0).then(|| std::time::Duration::from_secs(1) / self.fps)
    }

    fn labels(&self) -> bool {
        self.labels.load(Ordering::Relaxed)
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
        self.maybe_tick();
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
    if options.large_packets {
        config = config.with_scaled_payload_budget(lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET);
    }

    // **The two lines this whole brief is about.** The producer hands over
    // planar 4:4:4 samples it wrote itself, and the codec is configured
    // 4:4:4 (ADR 0026 decision 4). They are equal, so the surface rule
    // engages and nothing converts or stages anywhere on this path. The
    // compositor writes them on the GPU, which on Linux is what earns it
    // dma-bufs (LX-11).
    config.producer = ProducerFrames::GpuPlanar {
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

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_stream::DurationSnapshot;

    /// One tick per interval, however many frames arrive in it.
    ///
    /// A wall composes sixty times a second and every submitted frame
    /// asks whether a tick is due; a file with sixty lines a second would
    /// be the instrument defeating its own purpose.
    #[test]
    fn a_tick_is_due_once_per_interval_however_many_frames_arrive() {
        let start = Instant::now();
        let mut clock = TickClock {
            started: start,
            last: None,
        };

        // The first frame of a run ticks: a soak's first line should
        // describe its first second, not its second one.
        assert!(clock.due(start).is_some());
        // Then every frame inside that second is refused.
        for frame in 1..60 {
            let at = start + Duration::from_millis(frame * 16);
            assert!(
                clock.due(at).is_none(),
                "a second tick inside one interval, at {frame} frames in"
            );
        }
        // And the interval boundary ticks again, reporting the run's age
        // rather than the interval's.
        let elapsed = clock
            .due(start + TICK)
            .expect("the interval boundary ticks");
        assert_eq!(
            elapsed, TICK,
            "a tick reports how long the run has been going"
        );
    }

    /// A wall that hands out more than one sink still writes one line per
    /// interval: the cadence is the sender's, not the sink's.
    #[test]
    fn several_sinks_share_one_cadence() {
        let start = Instant::now();
        let clock = Arc::new(Mutex::new(TickClock {
            started: start,
            last: None,
        }));
        let ticks = (0..3)
            .filter(|_| {
                clock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .due(start)
                    .is_some()
            })
            .count();
        assert_eq!(ticks, 1, "three sinks, one instant, one line");
    }

    /// **The record a soak analysis reads months later**, pinned by its
    /// field names.
    ///
    /// The 2026-09-16 GPU-encode soak lost its encode-ms trend entirely;
    /// the three `encode_interval_*` fields are what make that
    /// recoverable from the file, and a rename would break the analysis
    /// silently.
    #[test]
    fn the_tick_carries_the_interval_figures_under_their_own_names() {
        let file = tick_to_file();
        for field in [
            "encode_interval_frames",
            "encode_interval_mean_ns",
            "encode_interval_worst_ns",
        ] {
            assert!(file.contains(field), "{field} missing from:\n{file}");
        }
        // The interval's numbers, not the run's: 40 frames at 9 ms, on a
        // sender whose lifetime mean is far lower.
        assert!(file.contains("\"encode_interval_frames\":40"), "{file}");
        assert!(
            file.contains("\"encode_interval_mean_ns\":9000000"),
            "{file}"
        );
        assert!(
            file.contains("\"encode_interval_worst_ns\":12000000"),
            "{file}"
        );
        // And the cumulative half, which the teardown panel also prints.
        assert!(file.contains("\"frames_sent\":1200"), "{file}");
        assert!(file.contains("\"elapsed_ms\":20000"), "{file}");
        assert!(file.contains("coded_sender_tick"), "{file}");
    }

    /// Write one tick into a fresh run log and hand back the file.
    fn tick_to_file() -> String {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-c08-tick-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("a scratch log directory");
        let path = dir.join("run.jsonl");
        lunalux_log::start_or_say(
            lunalux_log::LogOptions::new(dir.clone(), "c08-test", lunalux_log::BUILD)
                .at(Some(path.clone())),
        );

        let stats = CodedSenderStatsSnapshot {
            frames_sent: 1200,
            packets_queued: 48_000,
            coded_bytes: 900_000_000,
            ..Default::default()
        };
        // Minute 20 of a soak, in the shape the knee would take: this
        // interval ran at 9 ms a frame where the run's own mean is lower.
        let interval = CodedSenderInterval {
            encode: DurationSnapshot {
                count: 40,
                total_ns: 360_000_000,
                mean_ns: 9_000_000,
                worst_ns: 12_000_000,
            },
            ..Default::default()
        };
        emit_tick("pyrowave", Duration::from_secs(20), &stats, &interval);
        lunalux_log::stop();

        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        let _ = std::fs::remove_dir_all(&dir);
        text
    }
}
