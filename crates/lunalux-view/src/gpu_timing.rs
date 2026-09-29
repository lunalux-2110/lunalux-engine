//! What each stage of a window's pass costs the GPU (MV-19).
//!
//! The wall's 4K re-send took lab-brat's GPU from ~20 % to 99 % (R-47), and
//! "the GPU is busy" does not say which work to cut. So every pass this
//! window records carries a pair of GPU timestamps, and the pairs are
//! summed by stage:
//!
//! | stage         | the passes                                            |
//! |---------------|-------------------------------------------------------|
//! | `tiles`       | each tile's unpack (raw) or plane conversion (coded), |
//! |               | and the GPU pack a re-sending wall adds to a coded    |
//! |               | tile                                                  |
//! | `clear`       | the wall's planes set to legal black                  |
//! | `compose`     | the tiles drawn into the wall's planes                |
//! | `words_paint` | egui painting the wall's UMDs at the wall's raster    |
//! | `words_burn`  | those words burnt into the planes                     |
//! | `window`      | the window's own draw: the tiles' blits and egui      |
//!
//! **What is not here.** The codec's encode runs on the plugin's own Metal
//! queue, which this window cannot put a timestamp in; the sender reports
//! it (`encode … ms`) by the clock. `write_buffer`'s copy of a raw frame
//! is not a pass either — it is timed on the CPU as `upload … copy`. So
//! this is the part of the GPU's day that is *ours*, and the Utilization
//! page's GPU figure less this is, near enough, the codec.
//!
//! **How.** Apple GPUs sample counters at stage boundaries only, so the
//! timestamps are the pass-level ones WebGPU defines (`timestamp_writes`),
//! which is why each stage is its own pass. The values come back through
//! a small ring of readback buffers mapped asynchronously a pass or two
//! later: nothing here waits for the GPU. A frame whose ring slot is still
//! in flight is simply not timed, and the figures are means over the
//! frames that were.
//!
//! A device without `TIMESTAMP_QUERY` gets a timer that times nothing and
//! reports nothing, at the cost of one `Option` check per pass.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A stage of the pass, as the budget names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Tiles,
    Clear,
    Compose,
    WordsPaint,
    WordsBurn,
    /// The raw wall packed into pgroups on the GPU (LX-11, Linux).
    Pack,
    Window,
}

const STAGES: [Stage; 7] = [
    Stage::Tiles,
    Stage::Clear,
    Stage::Compose,
    Stage::WordsPaint,
    Stage::WordsBurn,
    Stage::Pack,
    Stage::Window,
];

impl Stage {
    fn index(self) -> usize {
        self as usize
    }

    /// The key a run log's `gpu_budget` event carries this stage under.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Stage::Tiles => "tiles_ms",
            Stage::Clear => "clear_ms",
            Stage::Compose => "compose_ms",
            Stage::WordsPaint => "words_paint_ms",
            Stage::WordsBurn => "words_burn_ms",
            Stage::Pack => "pack_ms",
            Stage::Window => "window_ms",
        }
    }

    /// The word the debug block and the closing line use.
    fn word(self) -> &'static str {
        match self {
            Stage::Tiles => "tiles",
            Stage::Clear => "clear",
            Stage::Compose => "compose",
            Stage::WordsPaint => "words paint",
            Stage::WordsBurn => "words burn",
            Stage::Pack => "pack",
            Stage::Window => "window",
        }
    }
}

/// Passes one frame can time. A 4x4 wall with two re-sends records about
/// 16 tile passes, 2 × 4 wall passes and the window: 64 leaves room.
const PASSES_PER_FRAME: u32 = 64;
/// Frames whose timestamps can be on their way back at once. The readback
/// is a frame or two behind; four keeps a busy GPU from costing samples.
const RING: usize = 4;
/// One budget a second, like every other tick in the run log.
const WINDOW: Duration = Duration::from_secs(1);
/// A pass that claims longer than this is a timestamp from a pass that
/// never ran (an encoder dropped on an error path), not a measurement.
const IMPLAUSIBLE_NS: f64 = 1.0e9;

const PENDING: u8 = 0;
const MAPPED: u8 = 1;
const FAILED: u8 = 2;

/// GPU time by stage, over some frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuBudget {
    /// Frames whose timestamps came back.
    pub frames: u64,
    /// Passes the window ran, timed or not.
    pub passes: u64,
    /// Wall-clock seconds the budget covers.
    pub seconds: f64,
    ns: [f64; STAGES.len()],
}

impl GpuBudget {
    /// Mean GPU milliseconds per timed frame for one stage.
    pub(crate) fn stage_ms(&self, stage: Stage) -> f64 {
        match self.frames {
            0 => 0.0,
            n => self.ns[stage.index()] / 1.0e6 / n as f64,
        }
    }

    /// Mean GPU milliseconds per timed frame, all stages.
    pub(crate) fn total_ms(&self) -> f64 {
        STAGES.iter().map(|&stage| self.stage_ms(stage)).sum()
    }

    /// Passes per second of wall clock.
    pub(crate) fn fps(&self) -> f64 {
        if self.seconds > 0.0 {
            self.passes as f64 / self.seconds
        } else {
            0.0
        }
    }

    /// The share of the GPU's time these stages took: milliseconds per
    /// frame times passes per second, over a second. An estimate when not
    /// every pass was timed — the untimed ones are assumed to cost the
    /// same as the timed ones, which is what a mean means.
    pub(crate) fn busy(&self) -> f64 {
        self.total_ms() * self.fps() / 1000.0
    }

    fn add(&mut self, other: &GpuBudget) {
        self.frames += other.frames;
        self.passes += other.passes;
        self.seconds += other.seconds;
        for (mine, theirs) in self.ns.iter_mut().zip(other.ns) {
            *mine += theirs;
        }
    }

    /// The whole budget on one line: every stage that cost anything, then
    /// the total.
    pub(crate) fn line(&self) -> String {
        let mut parts: Vec<String> = STAGES
            .iter()
            .filter(|&&stage| self.ns[stage.index()] > 0.0)
            .map(|&stage| format!("{} {:.2}", stage.word(), self.stage_ms(stage)))
            .collect();
        if parts.is_empty() {
            parts.push("nothing timed".to_string());
        }
        format!(
            "GPU ms/frame: {} = {:.2}, {:.0} % of the GPU at {:.1} passes/s ({} of {} passes timed)",
            parts.join(" · "),
            self.total_ms(),
            100.0 * self.busy(),
            self.fps(),
            self.frames,
            self.passes
        )
    }

    /// The debug block's lines: the total, then each stage that cost
    /// anything.
    pub(crate) fn debug_lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "GPU, ours: {:.2} ms/frame, {:.0} % at {:.0} fps",
            self.total_ms(),
            100.0 * self.busy(),
            self.fps()
        )];
        for &stage in &STAGES {
            if self.ns[stage.index()] > 0.0 {
                lines.push(format!(
                    "  {:<11} {:>6.2}",
                    stage.word(),
                    self.stage_ms(stage)
                ));
            }
        }
        lines
    }

    /// One `gpu_budget` event in the run log.
    pub(crate) fn log(&self) {
        if !lunalux_log::is_on() {
            return;
        }
        let mut event = lunalux_log::event("gpu_budget")
            .field("frames", self.frames)
            .field("passes", self.passes)
            .field("seconds", self.seconds)
            .field("total_ms", self.total_ms())
            .field("busy", self.busy());
        for &stage in &STAGES {
            event = event.field(stage.key(), self.stage_ms(stage));
        }
        event.emit();
    }
}

/// One ring slot: a query set, where it resolves to, and what it timed.
struct Slot {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// The stage of each pass this slot's pairs belong to, in order.
    stages: Vec<Stage>,
    /// Set while the readback is mapping; its state says how it went.
    in_flight: Option<Arc<AtomicU8>>,
}

struct Inner {
    period_ns: f64,
    slots: Vec<Slot>,
    /// The slot this frame's passes write into, if one was free.
    current: Option<usize>,
    /// Pairs handed out this frame. A `Cell` so passes can be recorded
    /// against `&self` while other fields of the window are borrowed.
    next: Cell<u32>,
    stages: RefCell<Vec<Stage>>,
    window: GpuBudget,
    window_started: Instant,
    whole: GpuBudget,
    last: Option<GpuBudget>,
}

/// A window's GPU timer. See the module docs.
pub(crate) struct GpuTimer {
    inner: Option<Inner>,
}

impl GpuTimer {
    /// A timer for this device, or one that times nothing when the device
    /// cannot (no `TIMESTAMP_QUERY`), or when `LUNALUX_GPU_TIMING=off`.
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let off = std::env::var("LUNALUX_GPU_TIMING").is_ok_and(|v| v == "off");
        if off || !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return Self::disabled();
        }
        let bytes = u64::from(PASSES_PER_FRAME) * 2 * 8;
        let slots = (0..RING)
            .map(|_| Slot {
                set: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("gpu budget"),
                    ty: wgpu::QueryType::Timestamp,
                    count: PASSES_PER_FRAME * 2,
                }),
                resolve: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gpu budget resolve"),
                    size: bytes,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                readback: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gpu budget readback"),
                    size: bytes,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                stages: Vec::with_capacity(PASSES_PER_FRAME as usize),
                in_flight: None,
            })
            .collect();
        Self {
            inner: Some(Inner {
                period_ns: f64::from(queue.get_timestamp_period()),
                slots,
                current: None,
                next: Cell::new(0),
                stages: RefCell::new(Vec::with_capacity(PASSES_PER_FRAME as usize)),
                window: GpuBudget::default(),
                window_started: Instant::now(),
                whole: GpuBudget::default(),
                last: None,
            }),
        }
    }

    /// A timer that times nothing: for callers outside a window's pass.
    pub(crate) const fn disabled() -> Self {
        Self { inner: None }
    }

    /// Start a frame: take in whatever has come back, and pick a free slot
    /// for this frame's passes (none free: this frame is not timed).
    pub(crate) fn begin_frame(&mut self) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        inner.collect();
        inner.window.passes += 1;
        inner.current = inner.slots.iter().position(|slot| slot.in_flight.is_none());
        inner.next.set(0);
        inner.stages.borrow_mut().clear();
    }

    fn pair(&self, stage: Stage) -> Option<(&wgpu::QuerySet, u32)> {
        let inner = self.inner.as_ref()?;
        let slot = &inner.slots[inner.current?];
        let pair = inner.next.get();
        if pair >= PASSES_PER_FRAME {
            return None;
        }
        inner.next.set(pair + 1);
        inner.stages.borrow_mut().push(stage);
        Some((&slot.set, pair * 2))
    }

    /// The timestamp writes for one compute pass of `stage`, if this frame
    /// is being timed.
    pub(crate) fn compute(&self, stage: Stage) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
        self.pair(stage)
            .map(|(query_set, at)| wgpu::ComputePassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: Some(at),
                end_of_pass_write_index: Some(at + 1),
            })
    }

    /// The same for a render pass.
    pub(crate) fn render(&self, stage: Stage) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        self.pair(stage)
            .map(|(query_set, at)| wgpu::RenderPassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: Some(at),
                end_of_pass_write_index: Some(at + 1),
            })
    }

    /// Finish the frame: resolve its timestamps and start reading them
    /// back. Submitted after every pass of the frame, so queue order puts
    /// the resolve behind them.
    pub(crate) fn end_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        let Some(index) = inner.current.take() else {
            return;
        };
        let pairs = inner.next.get();
        if pairs == 0 {
            return;
        }
        let slot = &mut inner.slots[index];
        let bytes = u64::from(pairs) * 2 * 8;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu budget"),
        });
        encoder.resolve_query_set(&slot.set, 0..pairs * 2, &slot.resolve, 0);
        encoder.copy_buffer_to_buffer(&slot.resolve, 0, &slot.readback, 0, bytes);
        queue.submit([encoder.finish()]);
        let state = Arc::new(AtomicU8::new(PENDING));
        let flag = Arc::clone(&state);
        slot.readback
            .slice(0..bytes)
            .map_async(wgpu::MapMode::Read, move |result| {
                flag.store(
                    if result.is_ok() { MAPPED } else { FAILED },
                    Ordering::Release,
                );
            });
        slot.in_flight = Some(state);
        slot.stages.clear();
        slot.stages.extend(inner.stages.borrow().iter().copied());
    }

    /// The last whole second's budget, when a second has just ended — for
    /// the run log and the debug block. `None` in between.
    pub(crate) fn tick(&mut self, now: Instant) -> Option<GpuBudget> {
        let inner = self.inner.as_mut()?;
        let elapsed = now.saturating_duration_since(inner.window_started);
        if elapsed < WINDOW {
            return None;
        }
        let mut done = std::mem::take(&mut inner.window);
        done.seconds = elapsed.as_secs_f64();
        inner.window_started = now;
        inner.whole.add(&done);
        inner.last = Some(done);
        Some(done)
    }

    /// Everything timed so far, over whole seconds.
    pub(crate) fn whole_run(&self) -> Option<GpuBudget> {
        self.inner
            .as_ref()
            .map(|inner| inner.whole)
            .filter(|budget| budget.frames > 0)
    }
}

impl Inner {
    /// Add every slot whose timestamps have come back to the running
    /// budget, and free it.
    fn collect(&mut self) {
        for slot in &mut self.slots {
            let Some(state) = slot.in_flight.as_ref() else {
                continue;
            };
            match state.load(Ordering::Acquire) {
                PENDING => continue,
                MAPPED => {
                    let pairs = slot.stages.len();
                    let mut frame = [0.0f64; STAGES.len()];
                    if let Ok(bytes) = slot
                        .readback
                        .slice(0..(pairs as u64) * 16)
                        .get_mapped_range()
                    {
                        for (stage, pair) in slot.stages.iter().zip(bytes.chunks_exact(16)) {
                            let begin = u64::from_le_bytes(pair[..8].try_into().expect("8 bytes"));
                            let end = u64::from_le_bytes(pair[8..].try_into().expect("8 bytes"));
                            if begin == 0 || end < begin {
                                continue;
                            }
                            let ns = (end - begin) as f64 * self.period_ns;
                            if ns < IMPLAUSIBLE_NS {
                                frame[stage.index()] += ns;
                            }
                        }
                    }
                    slot.readback.unmap();
                    self.window.frames += 1;
                    for (total, ns) in self.window.ns.iter_mut().zip(frame) {
                        *total += ns;
                    }
                }
                _ => {}
            }
            slot.in_flight = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_reads_as_means_per_frame() {
        let mut budget = GpuBudget {
            frames: 2,
            passes: 60,
            seconds: 1.0,
            ..Default::default()
        };
        budget.ns[Stage::Compose.index()] = 3.0e6;
        budget.ns[Stage::Window.index()] = 1.0e6;
        assert!((budget.stage_ms(Stage::Compose) - 1.5).abs() < 1e-9);
        assert!((budget.total_ms() - 2.0).abs() < 1e-9);
        // 2 ms a frame at 60 passes a second is 12 % of the GPU.
        assert!((budget.busy() - 0.12).abs() < 1e-9);
        let line = budget.line();
        assert!(line.contains("compose 1.50"), "{line}");
        assert!(
            !line.contains("clear"),
            "a stage that cost nothing is left out: {line}"
        );
    }

    #[test]
    fn an_empty_budget_says_so() {
        let budget = GpuBudget::default();
        assert_eq!(budget.total_ms(), 0.0);
        assert!(budget.line().contains("nothing timed"));
    }

    #[test]
    fn a_disabled_timer_hands_out_no_writes_and_reports_nothing() {
        let mut timer = GpuTimer::disabled();
        timer.begin_frame();
        assert!(timer.compute(Stage::Tiles).is_none());
        assert!(timer.render(Stage::Window).is_none());
        assert!(timer.tick(Instant::now() + WINDOW * 2).is_none());
        assert!(timer.whole_run().is_none());
    }
}
