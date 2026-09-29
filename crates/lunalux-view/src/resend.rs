//! The composed wall, on its way out as its own stream.
//!
//! This module is the *render thread's* half of MV-02: it composes, waits
//! for the GPU, and hands frames over.
//!
//! # Where this module is whole
//!
//! On macOS and, since LX-11, Linux: the compositor writes into plane
//! textures imported from an `IOSurface` (ADR 0025) or a dma-buf. Anywhere
//! else it is [`WallSink`] and [`ComposeStats`] only — the trait the tool
//! implements and the counters it reports — and [`Resend`] is compiled
//! away rather than left to construct and do nothing, which is what keeps
//! `--resend` there a refusal instead of a silence.
//!
//! # The raw wall on Linux: packed on the GPU (LX-11)
//!
//! A Mac's raw (-20) re-send maps the composed surfaces and packs pgroups
//! on a worker thread. A Linux plane is a dma-buf in GPU memory that the
//! CPU cannot map, and reading 12 MB of 4:4:4 back so that half of the
//! chroma can be dropped would be the wrong copy. So a sink that says
//! [`WallSink::pgroups`] gets the wall packed on the GPU, 4:2:2 pixel groups
//! in the -20 frame's own layout (LX-09's `pack_planar`, the even chroma
//! columns), and read back as those bytes only — 5.2 MB at 1080p, not
//! 12.4 — in a [`PackedWall`].
//!
//! It knows nothing about codecs, SDP,
//! NMOS or IS-05 — [`WallSink`] is the whole of what it asks of whoever
//! wants the wall, and `lunalux-multiview` implements that over a
//! `lunalux_stream::CodedSender`. Keeping the trait this thin is what
//! keeps app-family invariant 2 true one layer up: the producer side stays
//! dumb, and "the producer" here is a window.
//!
//! # Why a frame is not submitted the moment it is composed
//!
//! `record` writes GPU commands; it does not run them. Submitting the
//! frame to the encoder right after recording would hand a plugin a
//! surface the compositor had not finished writing — a torn wall, at a
//! rate depending on how busy the GPU was, which is the worst kind of bug
//! to have. So a composed frame joins [`InFlight`] and is handed over from
//! the completion callback's flag on a later pass, in submission order.
//!
//! The cost is one frame of latency and it is worth naming rather than
//! hiding: the wall a receiver sees is the wall the window drew one pass
//! ago. The alternative — blocking the render thread on `poll(Wait)` —
//! would stall the picture to save that frame, which on this thread is
//! precisely the trade P-02 was written to refuse.
//!
//! # The two compose numbers, and what neither of them is
//!
//! **`cpu`** is the render thread's own cost: building the bind groups,
//! writing the uniforms, recording the pass and submitting it. That is the
//! figure that says whether composing steals time from the window, which
//! is the question P-02 made this thread's first concern.
//!
//! **`ready`** is submission to completion — how long from asking for the
//! wall to having one to hand over. It is **not** shader time and it has a
//! floor nothing can go under: the completion flag is set from a
//! callback, callbacks fire when the device is polled, and the device is
//! polled once a pass. So on a 60 Hz window `ready` sits at about one
//! frame period whatever the GPU actually did, and the honest reading is
//! "the wall is ready within a pass", not "composing costs 16 ms".
//!
//! **Pure GPU time for the compose pass is not measured here.** It would
//! want `TIMESTAMP_QUERY`, a query set and a readback, which is a real
//! amount of machinery for a number nothing yet has to act on. What the
//! run reports instead is the evidence that matters: `skipped` counts the
//! passes that found no free frame, i.e. the times the encoder and the
//! compositor together could not keep up with the window. A run whose
//! `skipped` is zero composed every pass it was asked to, and that is the
//! claim an operator needs.

use std::time::Duration;

// The in-flight queue and its completion flag belong to `Resend`, which is
// built where the compositor is; `ComposeStats` below needs only the
// duration.
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::Instant;

use lunalux_stream::PlanarFrame;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::compose::{ComposeError, TileSource, WallCompositor, Words};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::gpu_timing::GpuTimer;

/// Where a composed wall goes, and whether it wants one right now.
///
/// Implemented by the tool that owns the sender, so that this crate never
/// has to know what a codec is.
pub trait WallSink: Send {
    /// The raster to compose at. Fixed for the sink's life — a 2110 flow's
    /// raster does not change because a window was resized.
    fn raster(&self) -> (u32, u32);

    /// How many distinct frame-pool slots exist, so the compositor can
    /// size its table of imported textures once.
    fn slots(&self) -> usize;

    /// Whether the wall carries its tiles' words (MV-04).
    ///
    /// **True by default, and that default is the product choice**: a
    /// multiviewer output without UMD text is unfinished, so labels are
    /// what a wall does unless a tool's operator has said otherwise
    /// (`--resend-labels off`). The bare picture is the special case — it
    /// is for a downstream that burns in its own text, or for comparing
    /// against what MV-02 sent.
    fn labels(&self) -> bool {
        true
    }

    /// Per-plane samples and rows of a frame, for the texture import.
    fn plane_geometry(&self) -> ([usize; 3], [u32; 3]);

    /// Take a frame to compose into, or `None` when every one is out —
    /// which means the encoder is behind and this pass should skip rather
    /// than wait.
    fn acquire(&self) -> Option<PlanarFrame>;

    /// Hand a finished wall over.
    fn submit(&self, frame: PlanarFrame);

    /// Whether this sink wants the wall as packed 4:2:2 pixel groups
    /// rather than as planes (LX-11).
    ///
    /// Honoured on Linux, where the planes are dma-bufs the CPU cannot map
    /// and the raw re-send's pack is done on the GPU instead: such a sink
    /// is handed [`PackedWall`]s through [`Self::submit_pgroups`]. Elsewhere
    /// the planes are mapped where they are and this is not asked. False by
    /// default.
    fn pgroups(&self) -> bool {
        false
    }

    /// Hand a finished wall over, packed, to a sink whose [`Self::pgroups`]
    /// is true. By default the pgroups are dropped and the frame goes to
    /// [`Self::submit`].
    fn submit_pgroups(&self, wall: PackedWall) {
        self.submit(wall.into_frame());
    }

    /// What composing cost, handed back each pass.
    ///
    /// A push rather than a pull because of where the numbers live: the
    /// compositor is the render thread's and the panel is the tool's, and
    /// the render thread hands its counters back through a channel only at
    /// the very end of a run. Pushing them keeps the figure live — a panel
    /// can show it while the wall is up — for the cost of copying six
    /// fields sixty times a second.
    fn report_compose(&self, _stats: ComposeStats) {}

    /// How often the output sends a frame, when it says (MV-19).
    ///
    /// A 30 fps output on a 60 Hz window used to be composed sixty times a
    /// second and have every other wall thrown away by the sender's queue:
    /// half the compose, words and planes were for nothing. With a period
    /// the window composes only when the output is due one. `None` (the
    /// default) composes every pass, as before.
    fn frame_period(&self) -> Option<Duration> {
        None
    }

    /// Whether the sink wants frames at all.
    ///
    /// **This is where IS-05 lands.** A controller disabling the sender
    /// makes this false, and then nothing is composed — not composed and
    /// thrown away, not encoded and dropped at the socket. A disabled
    /// re-send costs this machine nothing, which is what "disable stops
    /// the transmission" has to mean on a path where composing is the
    /// expensive part.
    fn wants_frames(&self) -> bool;
}

/// A composed wall packed into ST 2110-20 pixel groups on the GPU and read
/// back (LX-11): what a [`WallSink::pgroups`] sink is handed on Linux.
///
/// Holds the frame the wall was composed into as well as the bytes, and
/// lets go of both together when dropped: the pool slot is what keeps the
/// compositor from packing the next wall into these bytes while they are
/// still being read.
pub struct PackedWall {
    buffer: Option<wgpu::Buffer>,
    bytes: usize,
    frame: Option<PlanarFrame>,
}

impl PackedWall {
    /// Read the wall as RFC 4175 4:2:2 pixel groups: rows of `width / 2`
    /// five-byte groups, back to back — exactly a -20 frame's bytes.
    pub fn with_pgroups<R>(&self, read: impl FnOnce(&[u8]) -> R) -> R {
        // Mapped by the render thread before this was handed over, so a
        // range that will not come is a buffer let go of: no bytes.
        match self.buffer.as_ref().map(|b| b.slice(..).get_mapped_range()) {
            Some(Ok(view)) => read(&view[..self.bytes.min(view.len())]),
            _ => read(&[]),
        }
    }

    /// How many bytes [`Self::with_pgroups`] reads.
    pub fn len(&self) -> usize {
        self.bytes
    }

    /// Whether there are no bytes, which a packed wall never is.
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// The frame alone, the bytes let go of.
    pub fn into_frame(mut self) -> PlanarFrame {
        self.release();
        self.frame.take().expect("a packed wall holds its frame")
    }

    fn release(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            buffer.unmap();
        }
    }
}

impl Drop for PackedWall {
    fn drop(&mut self) {
        // Unmapped before the frame goes back to its pool: the next wall
        // composed into this slot is packed into this same buffer, and a
        // copy into a mapped buffer is a validation error.
        self.release();
    }
}

/// A wall handed to the GPU and not yet handed to the encoder.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct InFlight {
    frame: Option<PlanarFrame>,
    done: Arc<AtomicBool>,
    submitted: Instant,
    /// The wall's pgroups, being read back (LX-11).
    #[cfg(target_os = "linux")]
    packed: Option<Mapping>,
}

/// A packed wall's read-back buffer between the GPU finishing and the CPU
/// having it mapped.
#[cfg(target_os = "linux")]
struct Mapping {
    staging: Option<wgpu::Buffer>,
    bytes: usize,
    /// `map_async` asked for.
    requested: bool,
    /// 0 while mapping, 1 mapped, 2 refused.
    state: Arc<AtomicU8>,
}

#[cfg(target_os = "linux")]
impl Drop for Mapping {
    fn drop(&mut self) {
        // A mapping dropped before it was handed over — the output was
        // switched off with a wall in flight — is cancelled, so the slot's
        // buffer is unmapped when the slot is next composed into.
        if let Some(staging) = self.staging.take() {
            if self.requested {
                staging.unmap();
            }
        }
    }
}

/// What the re-send did, for the panel.
#[derive(Debug, Clone, Copy, Default)]
pub struct ComposeStats {
    /// Walls composed and handed over.
    pub frames: u64,
    /// Passes that found no free frame — the encoder was behind.
    ///
    /// **The number that says whether the wall kept up.** Zero means every
    /// pass the window ran composed a frame; anything else is the
    /// compositor and the encoder together falling behind the display
    /// rate, and it is the first thing to look at before any timing.
    pub skipped_no_frame: u64,
    /// Passes where composing itself failed. Any non-zero value here is
    /// news; it means the wall stopped and the reason is in the log.
    pub failed: u64,
    /// Passes that composed nothing because the output was not yet due a
    /// frame (MV-19): a 30 fps output on a 60 Hz window leaves every other
    /// pass. Not a fault — the wall is keeping the output's rate.
    pub paced: u64,
    /// Command buffers recorded — what `cpu` is a mean over. Distinct from
    /// `frames`, which counts the ones that came back.
    recorded: u64,
    cpu_total: Duration,
    cpu_worst: Duration,
    total: Duration,
    worst: Duration,
}

impl ComposeStats {
    /// Mean render-thread cost of one compose, in milliseconds: bind
    /// groups, uniforms, recording and submission.
    pub fn cpu_mean_ms(&self) -> f64 {
        match self.recorded {
            0 => 0.0,
            n => self.cpu_total.as_secs_f64() * 1000.0 / n as f64,
        }
    }

    /// Worst single render-thread cost, in milliseconds.
    pub fn cpu_worst_ms(&self) -> f64 {
        self.cpu_worst.as_secs_f64() * 1000.0
    }

    /// Mean submission-to-ready time, in milliseconds. See the module
    /// docs: this has a floor of about one pass and is not shader time.
    pub fn ready_mean_ms(&self) -> f64 {
        match self.frames {
            0 => 0.0,
            n => self.total.as_secs_f64() * 1000.0 / n as f64,
        }
    }

    /// Worst single submission-to-ready time, in milliseconds.
    pub fn ready_worst_ms(&self) -> f64 {
        self.worst.as_secs_f64() * 1000.0
    }

    /// The panel line: what composing the wall cost, in both senses.
    pub fn line(&self) -> String {
        format!(
            "compose cpu {:.3} ms mean / {:.3} worst, ready {:.3} / {:.3} (a pass is the floor) \
             over {} frames; {} skipped for want of a frame, {} failed, {} passes left for the \
             output's rate",
            self.cpu_mean_ms(),
            self.cpu_worst_ms(),
            self.ready_mean_ms(),
            self.ready_worst_ms(),
            self.frames,
            self.skipped_no_frame,
            self.failed,
            self.paced
        )
    }
}

/// The render thread's re-send: a compositor, a sink, and the frames
/// between them.
///
/// Built on macOS and Linux — see this module's docs. The trait above is
/// everywhere.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub struct Resend {
    sink: Box<dyn WallSink>,
    compositor: WallCompositor,
    /// Which pool slots have had their surfaces imported.
    bound: Vec<bool>,
    in_flight: VecDeque<InFlight>,
    stats: ComposeStats,
    /// Said once, so a wall that cannot compose does not fill the log at
    /// sixty lines a second.
    complained: bool,
    /// When the output is next due a frame, for a sink with a
    /// [`WallSink::frame_period`].
    due: Option<Instant>,
    /// The GPU pack of a [`WallSink::pgroups`] sink (LX-11).
    #[cfg(target_os = "linux")]
    packer: Option<Packer>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Resend {
    /// Build the compositor this sink needs.
    pub fn new(
        device: &wgpu::Device,
        sink: Box<dyn WallSink>,
        streams: usize,
    ) -> Result<Self, ComposeError> {
        let (width, height) = sink.raster();
        let slots = sink.slots();
        let compositor = WallCompositor::new(device, width, height, slots, streams)?;
        #[cfg(target_os = "linux")]
        let packer = sink
            .pgroups()
            .then(|| Packer::new(device, width, height, slots));
        Ok(Self {
            sink,
            compositor,
            bound: vec![false; slots],
            in_flight: VecDeque::with_capacity(slots),
            stats: ComposeStats::default(),
            complained: false,
            due: None,
            #[cfg(target_os = "linux")]
            packer,
        })
    }

    /// The raster the wall is composed at.
    pub fn raster(&self) -> (u32, u32) {
        self.sink.raster()
    }

    /// Whether this wall carries its tiles' words.
    pub fn labels(&self) -> bool {
        self.sink.labels()
    }

    /// How often the output sends a frame, when it says
    /// ([`WallSink::frame_period`]): a half-rate window (MV-20) never
    /// draws less often than this.
    pub(crate) fn frame_period(&self) -> Option<Duration> {
        self.sink.frame_period()
    }

    /// Counters as of now.
    pub fn stats(&self) -> ComposeStats {
        self.stats
    }

    /// A tile's source buffer was replaced; drop bind groups naming it.
    pub fn invalidate(&mut self, stream: usize) {
        self.compositor.invalidate(stream);
    }

    /// A different set of streams is being shown.
    pub fn rebind(&mut self, device: &wgpu::Device, streams: usize) {
        self.compositor.invalidate_all(device, streams);
    }

    /// Where the wall's words are painted before [`Self::pass`] burns
    /// them in (MV-09).
    pub fn overlay_view(&self) -> &wgpu::TextureView {
        self.compositor.overlay_view()
    }

    /// Compose one wall and, if an earlier one has finished on the GPU,
    /// hand it to the sink.
    ///
    /// Called once per render pass, before the window's own draw so that
    /// the compose is at the head of the queue rather than behind a
    /// present.
    pub fn pass(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tiles: &[TileSource<'_>],
        words: bool,
    ) {
        let words = if words { Words::Unlisted } else { Words::None };
        self.pass_timed(device, queue, tiles, words, &GpuTimer::disabled());
    }

    /// Which painting of the words this wall's texture holds (MV-19).
    pub(crate) fn words_version(&self) -> Option<u64> {
        self.compositor.words_version()
    }

    /// The words were painted again, covering `blocks`.
    pub(crate) fn set_words(&mut self, queue: &wgpu::Queue, version: u64, blocks: &[u32]) {
        self.compositor.set_words(queue, version, blocks);
    }

    /// [`Self::pass`], its compose passes timed on the GPU (MV-19).
    pub(crate) fn pass_timed(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tiles: &[TileSource<'_>],
        words: Words,
        timer: &GpuTimer,
    ) {
        // Deliver first: a frame that finished during the last pass should
        // reach the encoder now rather than waiting for this one's work.
        self.deliver(device);

        if !self.sink.wants_frames() {
            // Disabled over IS-05. Let go of anything still held so the
            // pool is not kept half-empty by a sender that is not sending.
            self.in_flight.clear();
            return;
        }

        // MV-19: compose only what the output will send. A pass up to a
        // quarter period early still counts as due, so a 30 fps output on
        // a 60 Hz window takes every second pass rather than beating
        // against the window's jitter; the next due time advances by the
        // period, so the output's rate holds on average.
        let now = Instant::now();
        if let Some(period) = self.sink.frame_period() {
            if self.due.is_some_and(|due| now + period / 4 < due) {
                self.stats.paced += 1;
                return;
            }
        }

        let Some(frame) = self.sink.acquire() else {
            self.stats.skipped_no_frame += 1;
            self.sink.report_compose(self.stats);
            return;
        };
        let slot = frame.slot();

        if !self.bound.get(slot).copied().unwrap_or(false) {
            match self.bind(device, &frame) {
                Ok(()) => {
                    if slot >= self.bound.len() {
                        self.bound.resize(slot + 1, false);
                    }
                    self.bound[slot] = true;
                }
                Err(e) => {
                    self.complain(&e);
                    self.stats.failed += 1;
                    return;
                }
            }
        }

        if let Some(period) = self.sink.frame_period() {
            self.due = Some(match self.due {
                Some(due) if now < due + period => due + period,
                // The first frame, or a wall that fell a whole period
                // behind: start counting from now rather than composing a
                // burst to catch up.
                _ => now + period,
            });
        }

        let began = Instant::now();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("compose wall"),
        });
        if let Err(e) =
            self.compositor
                .record_timed(device, queue, &mut encoder, slot, tiles, words, timer)
        {
            self.complain(&format!("the wall could not be composed: {e}"));
            self.stats.failed += 1;
            return;
        }
        // LX-11: a raw wall on Linux is packed into pgroups behind the
        // compose, in the same submission, and read back as those bytes.
        #[cfg(target_os = "linux")]
        let packed = match self.packer.as_mut() {
            Some(packer) => {
                match packer.record(device, &mut encoder, &self.compositor, slot, timer) {
                    Some(mapping) => Some(mapping),
                    None => {
                        self.complain("the wall's planes could not be packed into pgroups");
                        self.stats.failed += 1;
                        return;
                    }
                }
            }
            None => None,
        };

        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        queue.submit([encoder.finish()]);
        // Timed to here: everything above is this thread's own work, and
        // everything below is waiting for somebody else's.
        let cpu = began.elapsed();
        self.stats.recorded += 1;
        self.stats.cpu_total += cpu;
        self.stats.cpu_worst = self.stats.cpu_worst.max(cpu);
        queue.on_submitted_work_done(move || flag.store(true, Ordering::Release));
        self.in_flight.push_back(InFlight {
            frame: Some(frame),
            done,
            submitted: Instant::now(),
            #[cfg(target_os = "linux")]
            packed,
        });
        self.sink.report_compose(self.stats);
    }

    /// Hand over every wall the GPU has finished with, oldest first.
    ///
    /// In order, because the callbacks fire in submission order and a
    /// receiver should see the walls in the order they were drawn. A frame
    /// whose predecessor is not done stays where it is rather than
    /// overtaking it.
    ///
    /// A packed wall (LX-11) is handed over once its bytes are mapped as
    /// well: the map is asked for when the GPU is done, and the device
    /// polled once without waiting, which is usually enough to have it.
    fn deliver(&mut self, device: &wgpu::Device) {
        #[cfg(not(target_os = "linux"))]
        let _ = device;
        while self
            .in_flight
            .front()
            .is_some_and(|entry| entry.done.load(Ordering::Acquire))
        {
            #[cfg(target_os = "linux")]
            if let Some(mapping) = self
                .in_flight
                .front_mut()
                .and_then(|entry| entry.packed.as_mut())
            {
                if !mapping.request() {
                    let _ = device.poll(wgpu::PollType::Poll);
                }
                if mapping.state.load(Ordering::Acquire) == MAPPING {
                    break;
                }
            }
            let mut entry = self.in_flight.pop_front().expect("just checked");
            let Some(frame) = entry.frame.take() else {
                continue;
            };
            let took = entry.submitted.elapsed();
            #[cfg(target_os = "linux")]
            if let Some(mut mapping) = entry.packed.take() {
                if mapping.state.load(Ordering::Acquire) != MAPPED {
                    self.complain("the packed wall could not be read back");
                    self.stats.failed += 1;
                    continue;
                }
                self.stats.frames += 1;
                self.stats.total += took;
                self.stats.worst = self.stats.worst.max(took);
                self.sink.submit_pgroups(PackedWall {
                    buffer: mapping.staging.take(),
                    bytes: mapping.bytes,
                    frame: Some(frame),
                });
                continue;
            }
            self.stats.frames += 1;
            self.stats.total += took;
            self.stats.worst = self.stats.worst.max(took);
            self.sink.submit(frame);
        }
    }

    /// Import a frame's planes for its slot, as whatever this platform's
    /// frames are.
    fn bind(&mut self, device: &wgpu::Device, frame: &PlanarFrame) -> Result<(), String> {
        let slot = frame.slot();
        #[cfg(target_os = "macos")]
        {
            let Some(handles) = frame.surface_handles() else {
                // Host planes. Not a slow path to take quietly — a wall
                // composed through host memory is the staging this whole
                // brief exists to avoid, and the tool refuses to start a
                // re-send that would do it. Reaching here means something
                // changed underneath that check.
                return Err(
                    "the wall's frames are host buffers, not surfaces — nothing composed"
                        .to_string(),
                );
            };
            let (samples, rows) = self.sink.plane_geometry();
            // SAFETY: the handles belong to `frame`, whose pool the sink
            // keeps alive for as long as this `Resend` exists.
            unsafe {
                self.compositor
                    .bind_slot(device, slot, handles, samples, rows)
            }
            .map_err(|e| format!("the wall's planes could not be imported: {e}"))
        }
        #[cfg(target_os = "linux")]
        {
            let Some(planes) = frame.dmabuf_planes() else {
                // The same refusal: the tool asks for GPU planes and says so
                // before a window opens when it cannot have them.
                return Err(
                    "the wall's frames are host buffers, not dma-bufs — nothing composed"
                        .to_string(),
                );
            };
            self.compositor
                .bind_slot_dmabufs(device, slot, planes)
                .map_err(|e| format!("the wall's planes could not be imported: {e}"))
        }
    }

    fn complain(&mut self, what: &str) {
        if !self.complained {
            self.complained = true;
            lunalux_log::say!("lunalux-multiview: {what}");
        }
    }
}

/// [`Mapping::state`]'s values.
#[cfg(target_os = "linux")]
const MAPPING: u8 = 0;
#[cfg(target_os = "linux")]
const MAPPED: u8 = 1;
#[cfg(target_os = "linux")]
const REFUSED: u8 = 2;

#[cfg(target_os = "linux")]
impl Mapping {
    /// Ask for the buffer to be mapped, once. Returns whether it already
    /// had been asked for.
    fn request(&mut self) -> bool {
        if self.requested {
            return true;
        }
        self.requested = true;
        if let Some(staging) = self.staging.as_ref() {
            let state = Arc::clone(&self.state);
            staging
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    state.store(
                        if result.is_ok() { MAPPED } else { REFUSED },
                        Ordering::Release,
                    );
                });
        } else {
            self.state.store(REFUSED, Ordering::Release);
        }
        false
    }
}

/// The raw wall's pack on Linux (LX-11): each pool slot's planes into
/// pgroups on the GPU, then into a buffer the CPU can map.
///
/// Two buffers a slot rather than one mappable storage buffer, because a
/// buffer that is both needs `MAPPABLE_PRIMARY_BUFFERS`, and the copy
/// between them is a few hundred microseconds of the GPU's copy engine at
/// 1080p. Allocated once a slot, on its first frame; the frame path
/// allocates nothing.
#[cfg(target_os = "linux")]
struct Packer {
    pass: crate::planar_view::PlanarPass,
    slots: Vec<Option<PackSlot>>,
    /// Bytes of one packed wall: `width / 2` groups of five bytes, a row.
    bytes: usize,
    /// The same, rounded up to a whole word for the GPU.
    padded: u64,
}

#[cfg(target_os = "linux")]
struct PackSlot {
    pgroups: wgpu::Buffer,
    staging: wgpu::Buffer,
    bind: wgpu::BindGroup,
}

#[cfg(target_os = "linux")]
impl Packer {
    fn new(device: &wgpu::Device, width: u32, height: u32, slots: usize) -> Self {
        let bytes = (width as usize / 2) * st2110_core::pgroup::PGROUP_BYTES * height as usize;
        Self {
            pass: crate::planar_view::PlanarPass::new(device),
            slots: (0..slots).map(|_| None).collect(),
            bytes,
            padded: (bytes as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT),
        }
    }

    /// Record the pack of `slot`'s planes, and the copy out, into
    /// `encoder`; `None` when the slot has no planes to pack.
    fn record(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        compositor: &WallCompositor,
        slot: usize,
        timer: &GpuTimer,
    ) -> Option<Mapping> {
        if slot >= self.slots.len() {
            self.slots.resize_with(slot + 1, || None);
        }
        if self.slots[slot].is_none() {
            let planes = compositor.plane_bytes(slot)?;
            let buffer = |label, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: self.padded,
                    usage,
                    mapped_at_creation: false,
                })
            };
            let pgroups = buffer(
                "wall pgroups",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            );
            let staging = buffer(
                "wall pgroups read back",
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            );
            let bind = self.pass.bind_pack(device, &pgroups, planes);
            self.slots[slot] = Some(PackSlot {
                pgroups,
                staging,
                bind,
            });
        }
        let packed = self.slots[slot].as_ref()?;
        self.pass.record_pack(
            encoder,
            &packed.bind,
            self.padded,
            timer,
            crate::gpu_timing::Stage::Pack,
        );
        encoder.copy_buffer_to_buffer(&packed.pgroups, 0, &packed.staging, 0, self.padded);
        Some(Mapping {
            staging: Some(packed.staging.clone()),
            bytes: self.bytes,
            requested: false,
            state: Arc::new(AtomicU8::new(MAPPING)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_line_reads_as_a_measurement_even_before_a_frame() {
        // A zero-frame run must not divide by zero, and must say plainly
        // that it composed nothing rather than printing NaN at an
        // operator.
        let stats = ComposeStats::default();
        assert_eq!(stats.cpu_mean_ms(), 0.0);
        assert_eq!(stats.ready_mean_ms(), 0.0);
        assert!(stats.line().contains("over 0 frames"), "{}", stats.line());
    }

    #[test]
    fn mean_and_worst_are_reported_separately() {
        let mut stats = ComposeStats {
            frames: 2,
            ..Default::default()
        };
        stats.total = Duration::from_micros(3000);
        stats.worst = Duration::from_micros(2500);
        stats.recorded = 4;
        stats.cpu_total = Duration::from_micros(800);
        stats.cpu_worst = Duration::from_micros(500);
        assert!((stats.ready_mean_ms() - 1.5).abs() < 1e-9);
        assert!((stats.ready_worst_ms() - 2.5).abs() < 1e-9);
        // The two are means over different counts on purpose: a frame is
        // recorded before it is ready, so at any moment there are more of
        // the first than the second.
        assert!((stats.cpu_mean_ms() - 0.2).abs() < 1e-9);
        assert!((stats.cpu_worst_ms() - 0.5).abs() < 1e-9);
    }
}
