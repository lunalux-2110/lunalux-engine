//! The wall, leaving this machine as an ordinary ST 2110-20 stream.
//!
//! MV-02's re-send is LunaLux-to-LunaLux: it is compressed, and a
//! Blackmagic converter or any third-party 2110-20 receiver cannot watch
//! it. This is the wall for everyone else — no codec anywhere on the path,
//! no plugin to install at the far end, nothing to decode. Point a plain
//! -20 receiver at it and the labelled wall is on the screen.
//!
//! # The path, and what it costs
//!
//! ```text
//!   tiles' wire bytes (already on the GPU for the window)
//!        └─▶ compose ─▶ three IOSurfaces, 4:4:4 10-bit planar
//!                 └─▶ readback ─▶ 4:4:4 → 4:2:2 ─▶ pack ─▶ the -20 sender
//! ```
//!
//! **On Linux (LX-11) the pack moves to the GPU.** The planes are dma-bufs
//! the CPU cannot map, so the render thread packs them into 4:2:2 pixel
//! groups behind the compose and reads back only those
//! (`lunalux_view::resend::PackedWall`): this thread's whole part is one
//! copy into the sender's frame.
//!
//! ```text
//!        └─▶ compose ─▶ three dma-bufs ─▶ pack (GPU) ─▶ readback ─▶ the -20 sender
//! ```
//!
//! **This path stages, and that is not a lapse — it is the format.**
//! ST 2110-20 carries RFC 4175 pixel groups; a GPU writes planes; so
//! somewhere the composed wall must reach host memory and be packed. The
//! difference from MV-02 is stated rather than hidden: the compressed
//! re-send's claim is that nothing converts or stages anywhere, and it
//! still doesn't — this is a second, independent sender that pays a
//! different bill, which is why it is **off by default** and why the panel
//! reports the bill in its three parts.
//!
//! The chroma planes are never read back whole: the down-sample takes the
//! even columns straight out of the mapped surface, because copying 8.3 MB
//! so that half can be dropped a moment later is bandwidth spent on
//! samples ST 2110-20 cannot carry. What is measured at 1080p60 on
//! prawnstar, release, while the same process receives and composes three
//! streams, is in this brief's SESSION-NOTES — and the three passes are
//! reported apart, because they are different work with different fixes.
//!
//! # Off the render thread, always
//!
//! That 4.5 ms happens on this module's own worker thread, never on the
//! thread that owes the window a picture (P-02). The render thread's whole
//! part in it is composing into a frame and handing it over; the frame
//! returns to its pool when the worker has packed it, so a worker that
//! falls behind costs composed frames the pool can't hand out — counted as
//! `skipped` — rather than a stuttering window.
//!
//! # Two senders, two NMOS identities
//!
//! The -20 wall registers on the machine's node under its own key and
//! label, so a controller sees the compressed and the raw wall as two
//! routable sources and starts or stops either without touching the other.
//! Both can run at once; each runs alone. See `nmos_sender`.

use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_sdp::model::Rational;
use lunalux_stream::{
    Engine, PlanarFrame, PlanarFramePool, Sender, SenderConfig, SenderStatsSnapshot,
    DEFAULT_PLANAR_POOL_FRAMES,
};
use lunalux_view::resend::{ComposeStats, PackedWall, WallSink};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::planar::{
    self, PlanarChroma, PlanarGeometry, PlanarPlane, PlanarPlaneMut, PLANAR_BYTES_PER_SAMPLE,
};

/// What an uncompressed re-send needs to know, from the command line.
///
/// Deliberately the same shape as [`crate::resend::ReSendOptions`] minus
/// everything about codecs: a wall is a wall, and the two senders differ
/// in what they put on the wire, not in how they are configured.
pub struct ReSend20Options {
    pub destination: SocketAddrV4,
    pub interface: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The key the node remembers this sender by — distinct from the
    /// compressed re-send's, or the second registration would replace the
    /// first (ADR 0022).
    pub key: String,
    /// What a controller sees.
    pub label: String,
    /// Skip the node entirely; the wall still goes where it was told.
    pub no_nmos: bool,
    pub node_service_port: u16,
    /// Whether the transmission starts on, for a run with no controller in
    /// it. A controller's activation still wins afterwards.
    pub start_enabled: bool,
    /// Whether the wall carries its tiles' names and no-signal lines
    /// (MV-04). On unless an operator said otherwise.
    pub labels: bool,
    /// Large packets (ADR 0035): the one 8000-byte payload budget, with
    /// the packet pool scaled to hold about the same bytes.
    pub large_packets: bool,
}

/// The running uncompressed re-send: a sender, the frames the compositor
/// writes, and the thread that turns one into the other.
pub struct ReSend20 {
    /// Held because it owns the session; never used after construction.
    _engine: Engine,
    sender: Arc<Sender>,
    /// The frames the compositor composes into — 4:4:4 10-bit planar, in
    /// platform surfaces, exactly as MV-02's are. What differs is where
    /// they go next.
    pool: PlanarFramePool,
    enabled: Arc<AtomicBool>,
    submitted: Arc<AtomicU64>,
    compose: Arc<Mutex<ComposeStats>>,
    budget: Arc<Mutex<FrameBudget>>,
    /// Dropped before the worker is joined, which is what ends it.
    to_worker: Option<mpsc::Sender<Wall>>,
    worker: Option<JoinHandle<()>>,
    /// The sender's NMOS presence, which lives as long as it.
    node: Option<crate::nmos_sender::SenderPresence>,
    raster: (u32, u32),
    /// Shared with every sink, read every frame (MV-10) — see `Resend`.
    labels: Arc<AtomicBool>,
    /// Held by every sink: see `Resend::released`.
    lease: Arc<()>,
    destination: SocketAddrV4,
    fps: u32,
    clock: String,
}

impl ReSend20 {
    /// Configure an ordinary -20 sender for the wall and start it.
    ///
    /// Everything a person can fix comes back here, before a window is
    /// opened: a geometry the packetizer will not carry, a socket that
    /// will not open, and the one this path adds — a machine that would
    /// not give us platform surfaces to compose into.
    pub fn start(options: &ReSend20Options) -> Result<Self, String> {
        // This machine's PTP clock when it has one (MV-10) — which is what
        // a converter or an LED processor receiving this needs: a -20 flow
        // on a free-running clock is the one they refuse.
        let (timebase, clock) = crate::clock::timebase();
        let mut engine = Engine::new(timebase);
        let sender = engine
            .add_sender(sender_config(options)?)
            .map_err(|e| format!("the wall's -20 sender would not start: {e}"))?;

        // The compositor writes plane textures imported from `IOSurface`s
        // (ADR 0025) and can do nothing with host buffers, so a pool that
        // came back as host planes is a refusal here rather than a wall
        // that never appears. `true` asks for surfaces: the argument is
        // named for the codec path's question — whether the consumer takes
        // the chroma these frames are in — and the answer for a producer
        // whose consumer is a memcpy is simply yes.
        //
        // On Linux (LX-11) the surfaces are dma-bufs, asked for as GPU
        // frames because nothing here writes them from the CPU.
        #[cfg(not(target_os = "linux"))]
        let pool = PlanarFramePool::new(
            options.width,
            options.height,
            PlanarChroma::Yuv444,
            true,
            DEFAULT_PLANAR_POOL_FRAMES,
        );
        #[cfg(target_os = "linux")]
        let pool = PlanarFramePool::gpu_resident(
            options.width,
            options.height,
            PlanarChroma::Yuv444,
            DEFAULT_PLANAR_POOL_FRAMES,
        );
        let pool = pool.map_err(|e| format!("the wall's frames: {e}"))?;
        if !pool.is_surface() {
            return Err(format!(
                "this machine would not allocate three {}x{} GPU surfaces for the wall \
                 (IOSurfaces on a Mac, dma-bufs on Linux), and the compositor composes into \
                 surfaces or not at all (ADR 0025, LX-11). The compressed re-send has the same \
                 requirement; a machine that refuses them can still receive and display, just \
                 not re-send.",
                options.width, options.height
            ));
        }

        let sender = Arc::new(sender);
        let enabled = Arc::new(AtomicBool::new(options.start_enabled));
        let budget = Arc::new(Mutex::new(FrameBudget::default()));

        let (to_worker, frames) = mpsc::channel::<Wall>();
        let worker = {
            let (sender, budget) = (Arc::clone(&sender), Arc::clone(&budget));
            let geometry = pool.geometry();
            std::thread::Builder::new()
                .name("lunalux-multiview-resend20".into())
                .spawn(move || convert_frames(&frames, &sender, geometry, &budget))
                .map_err(|e| format!("the -20 re-send's worker thread: {e}"))?
        };

        let node = (!options.no_nmos).then(|| {
            let counting = Arc::clone(&sender);
            crate::nmos_sender::SenderPresence::attach(
                crate::nmos_sender::Advert {
                    key: &options.key,
                    label: &options.label,
                    description: "The composed wall of the LunaLux multiviewer on this machine, \
                                  as an uncompressed ST 2110-20 flow any receiver can watch",
                    sdp: &sender.sdp(),
                    interface: options.interface.as_deref(),
                    node_service_port: options.node_service_port,
                    what: "-20 re-send",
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
            "lunalux-multiview: re-sending the wall as uncompressed ST 2110-20 to {} ({}x{} {} \
             fps, 4:2:2 10-bit — any -20 receiver can watch it, no codec anywhere), {clock}",
            options.destination,
            options.width,
            options.height,
            options.fps,
        );

        Ok(Self {
            _engine: engine,
            sender,
            pool,
            enabled,
            submitted: Arc::new(AtomicU64::new(0)),
            compose: Arc::new(Mutex::new(ComposeStats::default())),
            budget,
            to_worker: Some(to_worker),
            worker: Some(worker),
            node,
            raster: (options.width, options.height),
            labels: Arc::new(AtomicBool::new(options.labels)),
            lease: Arc::new(()),
            destination: options.destination,
            fps: options.fps,
            clock,
        })
    }

    /// The SDP a receiver is handed — an ordinary 2110-20 description,
    /// which is the whole point of this sender.
    pub fn sdp(&self) -> String {
        self.sender.sdp()
    }

    /// The sink the window composes into.
    pub fn sink(&self) -> Box<dyn WallSink> {
        Box::new(Sink20 {
            fps: self.fps,
            pool: self.pool.clone(),
            to_worker: self
                .to_worker
                .clone()
                .expect("the worker channel lives as long as the re-send"),
            enabled: Arc::clone(&self.enabled),
            submitted: Arc::clone(&self.submitted),
            compose: Arc::clone(&self.compose),
            raster: self.raster,
            labels: Arc::clone(&self.labels),
            _lease: Arc::clone(&self.lease),
        })
    }

    /// Burn the wall's words in, or stop (MV-10).
    pub fn set_labels(&self, on: bool) {
        self.labels.store(on, Ordering::Relaxed);
    }

    /// Stop composing into this sender, ahead of taking it down.
    pub fn stop_frames(&self) {
        self.enabled.store(false, Ordering::Relaxed);
    }

    /// Whether every sink this re-send handed out has been let go of.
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
        self.node
            .as_ref()
            .and_then(crate::nmos_sender::SenderPresence::identity)
    }

    /// What a controller calls it from now on (N-28) — the stream itself
    /// goes on as it was.
    pub fn relabel(&self, label: &str) {
        if let Some(node) = &self.node {
            node.relabel(label);
        }
    }

    /// Counters as of now — what actually left on the wire.
    pub fn stats(&self) -> SenderStatsSnapshot {
        self.sender.stats()
    }

    /// The pacer's figures and when the window's frames reached the sender
    /// against their slots (MV-22).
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

    /// What composing the wall cost — the same measurement MV-02 reports,
    /// for the second compositor.
    pub fn compose(&self) -> ComposeStats {
        *self
            .compose
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// **The number this brief exists to be able to print**: what a frame
    /// costs between the GPU and the wire, in its three parts.
    pub fn budget(&self) -> FrameBudget {
        *self
            .budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether the transmission is on right now — off when a controller
    /// stopped it over IS-05.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

impl Drop for ReSend20 {
    /// Ends the worker before the sender it feeds goes away.
    ///
    /// Dropping the channel is what tells the worker to stop: it is
    /// blocked in `recv`, which returns an error the moment the last
    /// sender handle is gone. Joining afterwards means no frame is being
    /// packed into a session that is being torn down underneath it.
    fn drop(&mut self) {
        self.to_worker.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// What one frame costs between the GPU and the wire, measured in the
/// three passes it really has.
///
/// Reported apart rather than as one number for the reason C-05 reported
/// unpack apart from encode: they are different work with different fixes.
/// Readback is memory bandwidth and the price of ST 2110-20 being a packed
/// format; the down-sample and the pack are per-sample CPU loops over
/// whole planes.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameBudget {
    /// Frames converted and handed to the sender.
    pub frames: u64,
    /// Frames dropped because the sender's own pool was empty — the wire
    /// is behind, not this thread.
    pub dropped_no_buffer: u64,
    /// Frames dropped because the composed planes would not map. Any
    /// non-zero value here is news.
    pub dropped_unreadable: u64,
    readback: Duration,
    readback_worst: Duration,
    down: Duration,
    pack: Duration,
    worst: Duration,
}

impl FrameBudget {
    fn mean_ms(&self, total: Duration) -> f64 {
        match self.frames {
            0 => 0.0,
            n => total.as_secs_f64() * 1000.0 / n as f64,
        }
    }

    /// GPU → host, per frame — the **luma** plane, which is the whole of
    /// what is copied: chroma is read as it is down-sampled.
    pub fn readback_mean_ms(&self) -> f64 {
        self.mean_ms(self.readback)
    }

    /// Worst single readback — the one a scheduler or a busy GPU shows up
    /// in.
    pub fn readback_worst_ms(&self) -> f64 {
        self.readback_worst.as_secs_f64() * 1000.0
    }

    /// 4:4:4 → 4:2:2, per frame, reading the chroma planes out of the
    /// mapped surfaces as it goes.
    pub fn down_mean_ms(&self) -> f64 {
        self.mean_ms(self.down)
    }

    /// Planar → pgroups, per frame.
    pub fn pack_mean_ms(&self) -> f64 {
        self.mean_ms(self.pack)
    }

    /// The whole per-frame bill, which is what has to fit in a frame
    /// period.
    pub fn total_mean_ms(&self) -> f64 {
        self.readback_mean_ms() + self.down_mean_ms() + self.pack_mean_ms()
    }

    /// The worst single frame, end to end.
    pub fn worst_ms(&self) -> f64 {
        self.worst.as_secs_f64() * 1000.0
    }

    /// The panel line: what a frame cost, in the three parts it has.
    pub fn line(&self) -> String {
        format!(
            "readback {:.3} ms mean / {:.3} worst, 4:4:4→4:2:2 {:.3}, pack {:.3} — {:.3} ms per \
             frame total ({:.3} worst) over {} frames; {} dropped for want of a send buffer, {} \
             unreadable",
            self.readback_mean_ms(),
            self.readback_worst_ms(),
            self.down_mean_ms(),
            self.pack_mean_ms(),
            self.total_mean_ms(),
            self.worst_ms(),
            self.frames,
            self.dropped_no_buffer,
            self.dropped_unreadable,
        )
    }
}

/// The `WallSink` the render thread sees. The same four questions and two
/// verbs MV-02's answers, and nothing in any of them about pgroups.
struct Sink20 {
    /// The output's rate, so the window composes only the frames it will
    /// send (MV-19).
    fps: u32,
    pool: PlanarFramePool,
    to_worker: mpsc::Sender<Wall>,
    enabled: Arc<AtomicBool>,
    submitted: Arc<AtomicU64>,
    compose: Arc<Mutex<ComposeStats>>,
    raster: (u32, u32),
    labels: Arc<AtomicBool>,
    /// The re-send's lease: see `ReSend20::released`.
    _lease: Arc<()>,
}

impl WallSink for Sink20 {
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
        self.pool.frames()
    }

    fn plane_geometry(&self) -> ([usize; 3], [u32; 3]) {
        let geometry = self.pool.geometry();
        (geometry.plane_samples(), geometry.plane_rows())
    }

    fn acquire(&self) -> Option<PlanarFrame> {
        self.pool.acquire()
    }

    /// Hand the composed wall to the worker.
    ///
    /// **Never blocks**, because this is the render thread: the pool is
    /// what limits how far ahead of the worker the compositor can get, and
    /// a worker that has fallen behind shows up as frames the pool cannot
    /// hand out (`skipped`) rather than as a window that stutters. A send
    /// that fails means the worker is gone, which happens only while the
    /// process is shutting down; the frame goes back to its pool as it
    /// drops.
    fn submit(&self, frame: PlanarFrame) {
        self.submitted.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_worker.send(Wall::Planes(frame));
    }

    /// On Linux the planes are dma-bufs the worker could not map, so the
    /// wall is packed on the GPU and handed over as pgroups (LX-11).
    fn pgroups(&self) -> bool {
        cfg!(target_os = "linux")
    }

    /// The same hand-over, packed. Never blocks, for `submit`'s reason.
    fn submit_pgroups(&self, wall: PackedWall) {
        self.submitted.fetch_add(1, Ordering::Relaxed);
        let _ = self.to_worker.send(Wall::Packed(wall));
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

/// A composed wall on its way to the worker: planes to map and pack (a
/// Mac), or pixel groups the GPU packed already (Linux, LX-11).
enum Wall {
    Planes(PlanarFrame),
    Packed(PackedWall),
}

/// Host room for one wall's planes, allocated once.
///
/// Three planes, not five, and the missing two are the point: **the
/// chroma planes are never read back at 4:4:4.** Copying 8.3 MB out of
/// the surfaces so that half of it can be dropped a moment later is 8.3 MB
/// of memory bandwidth spent on samples the wire cannot carry, so the
/// down-sample reads the mapped surface directly and writes the 4:2:2
/// plane the packer wants. Luma has no such choice — 4:2:2 keeps every
/// luma sample — so it is copied once and packed straight from.
struct Scratch {
    y: Vec<u8>,
    cb422: Vec<u8>,
    cr422: Vec<u8>,
    wide: PlanarGeometry,
    narrow: PlanarGeometry,
}

impl Scratch {
    fn new(geometry: PlanarGeometry) -> Result<Self, String> {
        let narrow = PlanarGeometry::new(geometry.width, geometry.height, PlanarChroma::Yuv422)
            .map_err(|e| format!("the wall's 4:2:2 geometry: {e}"))?;
        let wide = PlanarGeometry::new(geometry.width, geometry.height, PlanarChroma::Yuv444)
            .map_err(|e| format!("the wall's 4:4:4 geometry: {e}"))?;
        let small = narrow.plane_bytes();
        Ok(Self {
            y: vec![0u8; wide.plane_bytes()[0]],
            cb422: vec![0u8; small[1]],
            cr422: vec![0u8; small[2]],
            wide,
            narrow,
        })
    }
}

/// Turn composed walls into packed -20 frames until the channel closes.
///
/// One frame at a time, on this thread, deliberately: the render thread's
/// part ended when it handed the frame over, and everything here is the
/// price of ST 2110-20 being a packed format.
fn convert_frames(
    frames: &mpsc::Receiver<Wall>,
    sender: &Sender,
    geometry: PlanarGeometry,
    budget: &Mutex<FrameBudget>,
) {
    let mut scratch = match Scratch::new(geometry) {
        Ok(scratch) => scratch,
        Err(e) => {
            // Said once and then nothing is converted: the sender emits no
            // frames and the run's counters say zero, which is the honest
            // report of a wall that could not be prepared.
            lunalux_log::say!("lunalux-multiview: the -20 re-send cannot run: {e}");
            return;
        }
    };
    let mut said_unreadable = false;
    let (width, height) = (geometry.width, geometry.height);

    // The counters are locked only to record, never while a pass runs: the
    // panel reads them from the window thread, and a lock held across 4 ms
    // of conversion would be this thread deciding when the window may
    // draw.
    let note = |with: &dyn Fn(&mut FrameBudget)| {
        with(&mut budget.lock().unwrap_or_else(|p| p.into_inner()));
    };

    while let Ok(wall) = frames.recv() {
        let frame = match wall {
            Wall::Planes(frame) => frame,
            Wall::Packed(packed) => {
                send_packed(packed, sender, &note);
                continue;
            }
        };
        let began = Instant::now();
        let (mut readback, mut down) = (Duration::ZERO, Duration::ZERO);

        // --- readback and down-sample, both inside the one mapping.
        //
        // Luma is copied (4:2:2 keeps every luma sample), and chroma is
        // **down-sampled straight out of the surface**: taking the
        // left-sited even columns as they are read is one pass over 8.3 MB
        // instead of copying all of it to host memory and then dropping
        // half. The two are timed apart anyway, because "what does the
        // readback cost" is the question the brief asks and the answer
        // should not hide inside a conversion.
        let mut converted = true;
        let read = frame.read_planes(|planes, strides| {
            let luma = Instant::now();
            copy_plane(planes[0], strides[0], &mut scratch.y, scratch.wide, 0);
            readback = luma.elapsed();

            let chroma = Instant::now();
            let narrow_stride = scratch.narrow.plane_strides()[1];
            converted = [
                (planes[1], strides[1], &mut scratch.cb422),
                (planes[2], strides[2], &mut scratch.cr422),
            ]
            .into_iter()
            .all(|(from, from_stride, to)| {
                planar::down_chroma_444_to_422(
                    &PlanarPlane {
                        data: from,
                        stride: from_stride,
                    },
                    &mut PlanarPlaneMut {
                        data: to,
                        stride: narrow_stride,
                    },
                    width,
                    height,
                )
                .is_ok()
            });
            down = chroma.elapsed();
        });
        // Back to the pool here rather than at the end of the loop: the
        // compositor can be filling the next wall while this one is packed,
        // which is the whole reason this work is off the render thread.
        drop(frame);

        if !read {
            note(&|budget| budget.dropped_unreadable += 1);
            if !said_unreadable {
                said_unreadable = true;
                lunalux_log::say!(
                    "lunalux-multiview: the -20 re-send could not map the composed wall, so \
                     nothing was sent for that frame"
                );
            }
            continue;
        }
        if !converted {
            // Unreachable: every geometry here came from the one raster
            // `Scratch::new` was built with. Counted rather than panicked,
            // because a live wall is not the place to discover a geometry
            // disagreement.
            note(&|budget| budget.dropped_unreadable += 1);
            continue;
        }

        // --- pack: three planes into RFC 4175 pixel groups, straight into
        //     the sender's own frame buffer.
        let Some(mut buffer) = sender.acquire() else {
            // The sender's pool is empty: the wire is behind. Backpressure
            // rather than loss of anything that had been sent, and counted
            // so that a run which is dropping frames says so.
            note(&|budget| budget.dropped_no_buffer += 1);
            continue;
        };
        let pack_began = Instant::now();
        let packed = planar::pack_from_planar(
            &[
                // The luma plane is the *same* plane in both chroma
                // structures, so it is packed straight out of the readback
                // and never copied a second time.
                PlanarPlane {
                    data: &scratch.y,
                    stride: scratch.wide.plane_strides()[0],
                },
                PlanarPlane {
                    data: &scratch.cb422,
                    stride: scratch.narrow.plane_strides()[1],
                },
                PlanarPlane {
                    data: &scratch.cr422,
                    stride: scratch.narrow.plane_strides()[2],
                },
            ],
            width,
            height,
            buffer.fill_mut(),
        );
        let pack = pack_began.elapsed();
        if packed.is_err() {
            // As above, and for the same reason.
            note(&|budget| budget.dropped_unreadable += 1);
            continue;
        }
        let whole = began.elapsed();

        note(&|budget| {
            budget.frames += 1;
            budget.readback += readback;
            budget.readback_worst = budget.readback_worst.max(readback);
            budget.down += down;
            budget.pack += pack;
            budget.worst = budget.worst.max(whole);
        });
        sender.submit(buffer);
    }
}

/// A wall the GPU packed (LX-11): one copy into the sender's frame. Timed
/// as the readback, because that is what it is — the down-sample and the
/// pack were the GPU's, and cost this thread nothing.
fn send_packed(wall: PackedWall, sender: &Sender, note: &impl Fn(&dyn Fn(&mut FrameBudget))) {
    let Some(mut buffer) = sender.acquire() else {
        note(&|budget| budget.dropped_no_buffer += 1);
        return;
    };
    let began = Instant::now();
    let copied = wall.with_pgroups(|pgroups| {
        let to = buffer.fill_mut();
        match to.get_mut(..pgroups.len()) {
            Some(to) if !pgroups.is_empty() => {
                to.copy_from_slice(pgroups);
                true
            }
            _ => false,
        }
    });
    // The frame and its bytes go back before the send: the compositor can
    // pack the next wall into them while this one is on the wire.
    drop(wall);
    let readback = began.elapsed();
    if !copied {
        // A packed wall that is not the sender's frame size, or one whose
        // bytes would not map: counted, as an unreadable wall is.
        note(&|budget| budget.dropped_unreadable += 1);
        return;
    }
    note(&|budget| {
        budget.frames += 1;
        budget.readback += readback;
        budget.readback_worst = budget.readback_worst.max(readback);
        budget.worst = budget.worst.max(readback);
    });
    sender.submit(buffer);
}

/// One plane out of a mapped surface into host memory, row by row.
///
/// Row by row rather than in one `copy_from_slice` because the surface's
/// stride is the system's choice and the destination's is the tight one:
/// copying the whole allocation would carry the padding across and shear
/// the picture by a few samples a row on exactly the machines whose
/// surfaces are padded.
fn copy_plane(
    from: &[u8],
    from_stride: usize,
    to: &mut [u8],
    geometry: PlanarGeometry,
    plane: usize,
) {
    let row_bytes = geometry.plane_samples()[plane] * PLANAR_BYTES_PER_SAMPLE;
    let to_stride = geometry.plane_strides()[plane];
    let rows = geometry.plane_rows()[plane] as usize;
    for row in 0..rows {
        let source = &from[row * from_stride..][..row_bytes];
        to[row * to_stride..][..row_bytes].copy_from_slice(source);
    }
}

/// What the wall's -20 sender is.
fn sender_config(options: &ReSend20Options) -> Result<SenderConfig, String> {
    let mut config = SenderConfig::new(
        options.destination,
        // The format the wire carries and the SDP describes — and, unlike
        // the compressed re-send, also exactly what the producer hands
        // over. There is no codec in between to have an opinion.
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        options.width,
        options.height,
        Rational::new(options.fps, 1),
    )
    .map_err(|e| format!("the wall's -20 sender configuration: {e}"))?;

    config.name = format!("lunalux multiview — {}", options.label);
    config.interface = match &options.interface {
        Some(name) => lunalux_net::InterfaceSelector::Name(name.clone()),
        None => lunalux_net::InterfaceSelector::Default,
    };
    config.multicast_loop = options.destination.ip().is_multicast();
    if options.large_packets {
        config = config.with_scaled_payload_budget(lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::TimeBase;
    use std::net::Ipv4Addr;

    fn options(large_packets: bool) -> ReSend20Options {
        ReSend20Options {
            destination: SocketAddrV4::new(Ipv4Addr::new(239, 20, 2, 2), 20002),
            interface: None,
            width: 1920,
            height: 1080,
            fps: 60,
            key: "wall20".into(),
            label: "multiview.PGM raw".into(),
            no_nmos: true,
            node_service_port: 0,
            start_enabled: true,
            labels: true,
            large_packets,
        }
    }

    /// N-20: the uncompressed output's large packets are ADR 0035's one
    /// size — its file says `MAXUDP=8020` — and standard size says
    /// nothing, exactly as a pattern row's do.
    #[test]
    fn large_packets_make_the_walls_file_declare_8020() {
        let clock = lunalux_timebase::SystemTimeBase::new().quality();
        let standard = sender_config(&options(false)).unwrap();
        assert!(!standard
            .to_sdp_string(Ipv4Addr::LOCALHOST, &clock)
            .contains("MAXUDP"));
        let large = sender_config(&options(true)).unwrap();
        assert_eq!(
            large.payload_budget,
            lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET
        );
        assert_eq!(large.packet_buffer_bytes, 8000 + 12);
        let sdp = large.to_sdp_string(Ipv4Addr::LOCALHOST, &clock);
        assert!(sdp.contains("MAXUDP=8020"), "{sdp}");
    }
}
